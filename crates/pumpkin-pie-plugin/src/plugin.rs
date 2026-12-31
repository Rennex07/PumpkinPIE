//! The PumpkinPIE provider plugin.
//!
//! This crate is the Wasm component you drop into a server's `plugins/`
//! directory. It owns the expansion registry, answers `set_placeholders`, caches
//! what expansions allow it to, and exposes `/pie` for checking a config by hand.
//!
//! The protocol, the token scanner and the client live in `pumpkin-pie`, which
//! is a plain library. They are split because every plugin exports a symbol
//! called `init-plugin`, so a plugin that consumes PumpkinPIE cannot also link
//! a crate that exports one.
//!
//! The `Plugin` trait hands every callback `&self`, and command handlers must be
//! `'static`, so the state lives in a [`OnceLock`] rather than on the plugin
//! value. Nothing here holds a lock across a host call, because the host may
//! deliver an IPC callback back into this plugin before the call returns.

use std::borrow::Borrow;
use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use pumpkin_pie::builtins::{self, ResolveContext};
use pumpkin_pie::expansion::{Expansion, Registry};
use pumpkin_pie::protocol::{
    BatchEncoder, MAX_BATCH_LINES, MAX_ID_LENGTH, MAX_MESSAGE_BYTES, MAX_TEXT_LENGTH,
    ProtocolError, RegisteredPlaceholder, Request, ResolvedLine, Response, Success, decode_request,
    encode,
};
use pumpkin_pie::{IpcMessage, PluginId};
use pumpkin_plugin_api::{
    Context, Player, Plugin, PluginMetadata, Result, Server, permissions, register_plugin,
};
use tracing::{info, warn};

use crate::language::{ENGLISH, Language};

/// Version reported by `ping`.
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// An expansion is asked synchronously, so a misbehaving one could otherwise
/// ask for placeholders forever. This is the budget for one resolved line, not
/// one message, so a batch of a thousand lines is not penalised for being large.
const MAX_CALLBACKS_PER_LINE: usize = 16;

/// What one expansion's value is cached against.
type CacheKey = (String, String, String, Option<String>);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct SharedKey(Arc<CacheKey>);

impl Borrow<CacheKey> for SharedKey {
    fn borrow(&self) -> &CacheKey {
        self.0.as_ref()
    }
}

const MAX_CACHE_ENTRIES: usize = 4096;
const MAX_CACHE_BYTES: usize = 4 * MAX_MESSAGE_BYTES;
const CACHE_PRUNE_INTERVAL: usize = 256;

/// A cached expansion value, and when it was stored.
struct Cached {
    value: Option<String>,
    stored: Instant,
    ttl: Duration,
    size: usize,
    seq: u64,
}

/// Bounded FIFO expansion cache with incremental byte tracking and amortized
/// expiry pruning.
struct ExpansionCache {
    entries: HashMap<SharedKey, Cached>,
    order: VecDeque<(u64, SharedKey)>,
    next_seq: u64,
    used_bytes: usize,
    inserts_since_prune: usize,
}

impl ExpansionCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            next_seq: 0,
            used_bytes: 0,
            inserts_since_prune: 0,
        }
    }

    fn get(&mut self, key: &CacheKey, now: Instant) -> Option<Option<String>> {
        let entry = self.entries.get(key)?;
        if now.saturating_duration_since(entry.stored) >= entry.ttl {
            if let Some(removed) = self.entries.remove(key) {
                self.used_bytes -= removed.size;
            }
            return None;
        }
        Some(entry.value.clone())
    }

    fn insert(
        &mut self,
        key: CacheKey,
        value: Option<String>,
        ttl: Duration,
        now: Instant,
        max_entries: usize,
        max_bytes: usize,
    ) {
        if let Some(removed) = self.entries.remove(&key) {
            self.used_bytes -= removed.size;
        }
        let size = entry_size(&key, &value);
        if max_entries == 0 || size > max_bytes {
            self.compact_order_if_needed();
            return;
        }

        // Drain already-expired (or superseded) entries at the front in O(1)
        // amortized time, and only sweep the full table periodically to bound
        // mixed-TTL garbage without scanning on every insert.
        self.drain_expired_front(now);
        self.inserts_since_prune = self.inserts_since_prune.wrapping_add(1);
        if self.inserts_since_prune >= CACHE_PRUNE_INTERVAL {
            self.prune_expired(now);
        }

        while self.entries.len() >= max_entries || size > max_bytes.saturating_sub(self.used_bytes)
        {
            let Some((seq, oldest)) = self.order.pop_front() else {
                break;
            };
            let matches_live = self
                .entries
                .get(&oldest)
                .is_some_and(|item| item.seq == seq);
            if matches_live && let Some(item) = self.entries.remove(&oldest) {
                self.used_bytes -= item.size;
            }
        }

        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        let shared = SharedKey(Arc::new(key));
        self.order.push_back((seq, shared.clone()));
        self.entries.insert(
            shared,
            Cached {
                value,
                stored: now,
                ttl,
                size,
                seq,
            },
        );
        self.used_bytes += size;
        self.compact_order_if_needed();
    }

    fn retain_source_not(&mut self, sender: &str) {
        let mut removed_bytes = 0usize;
        self.entries.retain(|key, item| {
            let keep = key.0.0 != sender;
            if !keep {
                removed_bytes += item.size;
            }
            keep
        });
        self.used_bytes -= removed_bytes;
        self.compact_order_if_needed();
    }

    fn drain_expired_front(&mut self, now: Instant) {
        while let Some((seq, key)) = self.order.front() {
            let expired = match self.entries.get(key) {
                Some(item) if item.seq == *seq => {
                    now.saturating_duration_since(item.stored) >= item.ttl
                }
                _ => {
                    self.order.pop_front();
                    continue;
                }
            };
            if !expired {
                break;
            }
            if let Some((_, old_key)) = self.order.pop_front()
                && let Some(item) = self.entries.remove(&old_key)
            {
                self.used_bytes -= item.size;
            }
        }
    }

    fn prune_expired(&mut self, now: Instant) {
        self.inserts_since_prune = 0;
        let mut removed_bytes = 0usize;
        self.entries.retain(|_, item| {
            let keep = now.saturating_duration_since(item.stored) < item.ttl;
            if !keep {
                removed_bytes += item.size;
            }
            keep
        });
        self.used_bytes -= removed_bytes;
        self.compact_order_if_needed();
    }

    fn compact_order_if_needed(&mut self) {
        if self.order.len() > self.entries.len().saturating_mul(2).saturating_add(64) {
            self.order
                .retain(|(seq, key)| self.entries.get(key).is_some_and(|item| item.seq == *seq));
        }
    }

    #[cfg(test)]
    fn contains_key(&self, key: &CacheKey) -> bool {
        self.entries.contains_key(key)
    }

    #[cfg(test)]
    fn used_bytes(&self) -> usize {
        self.used_bytes
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

fn entry_size(key: &CacheKey, value: &Option<String>) -> usize {
    key.0.len()
        + key.1.len()
        + key.2.len()
        + key.3.as_ref().map_or(0, String::len)
        + value.as_ref().map_or(0, String::len)
}

fn cache_key(source: &str, viewer: &str, id: &str, argument: Option<&str>) -> CacheKey {
    (
        source.to_string(),
        viewer.to_string(),
        id.to_ascii_lowercase(),
        argument.map(str::to_string),
    )
}

fn cache_get(cache: &mut ExpansionCache, key: &CacheKey, now: Instant) -> Option<Option<String>> {
    cache.get(key, now)
}

fn cache_insert(
    cache: &mut ExpansionCache,
    key: CacheKey,
    value: Option<String>,
    ttl: Duration,
    now: Instant,
    max_entries: usize,
    max_bytes: usize,
) {
    cache.insert(key, value, ttl, now, max_entries, max_bytes);
}

/// Everything the provider owns.
struct State {
    registry: Mutex<Registry>,
    /// Keyed by expansion source, then by viewer and placeholder.
    cache: Mutex<ExpansionCache>,
    server: OnceLock<Server>,
}

static STATE: OnceLock<State> = OnceLock::new();

/// The provider's state.
///
/// # Panics
/// Panics if called before `on_load`, which the host does not do.
fn state() -> &'static State {
    STATE.get_or_init(|| State {
        registry: Mutex::new(Registry::new()),
        cache: Mutex::new(ExpansionCache::new()),
        server: OnceLock::new(),
    })
}

/// A poisoned lock is a bug, not a reason to stop resolving placeholders.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The server handle `on_load` was given.
///
/// # Panics
/// Panics if called before `on_load`.
pub fn server() -> &'static Server {
    state()
        .server
        .get()
        .expect("the server handle is only valid after on_load")
}

/// Resolves one line, returning the text and what stayed unresolved.
pub async fn resolve_line(viewer_name: Option<&str>, text: &str) -> ResolvedLine {
    try_resolve_line(viewer_name, text)
        .await
        .unwrap_or_else(|_| ResolvedLine {
            text: text.to_string(),
            unresolved: Vec::new(),
        })
}

pub(crate) async fn try_resolve_line(
    viewer_name: Option<&str>,
    text: &str,
) -> Result<ResolvedLine, ProtocolError> {
    if !text.as_bytes().contains(&b'%') {
        if text.len() > MAX_MESSAGE_BYTES {
            return Err(ProtocolError::TooLarge);
        }
        return Ok(ResolvedLine {
            text: text.to_string(),
            unresolved: Vec::new(),
        });
    }
    let server = server();
    let viewer = viewer_name.and_then(|name| server.get_player_by_name(name));
    try_resolve_line_with_viewer(viewer_name, viewer.as_ref(), text).await
}

async fn try_resolve_line_with_viewer(
    viewer_name: Option<&str>,
    viewer: Option<&Player>,
    text: &str,
) -> Result<ResolvedLine, ProtocolError> {
    if !text.as_bytes().contains(&b'%') {
        if text.len() > MAX_MESSAGE_BYTES {
            return Err(ProtocolError::TooLarge);
        }
        return Ok(ResolvedLine {
            text: text.to_string(),
            unresolved: Vec::new(),
        });
    }
    let viewer_key = viewer_name.unwrap_or_default();
    let budget = Cell::new(MAX_CALLBACKS_PER_LINE);

    let result =
        pumpkin_pie::tokens::try_substitute_async(text, MAX_MESSAGE_BYTES, async |id, argument| {
            resolve_one(viewer, viewer_key, id, argument, &budget).await
        })
        .await
        .map_err(|_| ProtocolError::TooLarge)?;
    Ok(ResolvedLine {
        text: result.text,
        unresolved: result.unresolved,
    })
}

/// Resolves a single placeholder, or `None` to leave it alone.
async fn resolve_one(
    viewer: Option<&Player>,
    viewer_key: &str,
    id: &str,
    argument: Option<&str>,
    budget: &Cell<usize>,
) -> Option<String> {
    let server = server();

    if let Some(builtin) = builtins::find(id) {
        let context = ResolveContext {
            server,
            viewer,
            argument,
        };
        return builtin.resolve(&context).await;
    }

    let expansion = lock(&state().registry).owner_of_arc(id)?;
    let ttl_ms = expansion.ttl_ms();
    let key = if ttl_ms > 0 {
        let key = cache_key(&expansion.source, viewer_key, id, argument);
        if let Some(cached) = cache_get(&mut lock(&state().cache), &key, Instant::now()) {
            return cached;
        }
        Some(key)
    } else {
        None
    };

    if budget.get() == 0 {
        warn!("callback budget spent, leaving {id} alone");
        return None;
    }
    budget.set(budget.get() - 1);

    let request = callback_request(
        &expansion,
        id,
        viewer.map(|player| player.get_name()),
        argument,
    )?;
    let value = ask_expansion(&expansion.source, &request).await;
    if let Some(key) = key {
        cache_insert(
            &mut lock(&state().cache),
            key,
            value.clone(),
            Duration::from_millis(ttl_ms),
            Instant::now(),
            MAX_CACHE_ENTRIES,
            MAX_CACHE_BYTES,
        );
    }
    value
}

fn callback_request(
    expansion: &Expansion,
    id: &str,
    viewer: Option<String>,
    argument: Option<&str>,
) -> Option<Request> {
    let (_, name) = id.split_once('_')?;
    Some(Request::OnRequest {
        namespace: expansion.namespace.clone(),
        id: id.to_string(),
        // Lowercased to match how `Registry::add` stores names. Sending it as
        // written meant `%myexp_COUNT%` reached the expansion as `COUNT`, which
        // no `match` arm for the registered `count` would ever hit, so the
        // placeholder silently stayed in the text.
        name: name.to_ascii_lowercase(),
        viewer,
        argument: argument.map(str::to_string),
    })
}

/// Every placeholder the provider knows, built in and contributed.
pub fn registered() -> Vec<RegisteredPlaceholder> {
    let mut entries: Vec<RegisteredPlaceholder> = builtins::BUILTINS
        .iter()
        .map(|builtin| RegisteredPlaceholder {
            id: builtin.id.to_string(),
            description: builtin.description.to_string(),
            namespace: namespace_of(builtin.id).to_string(),
            source: pumpkin_pie::PROVIDER.to_string(),
        })
        .collect();

    for expansion in lock(&state().registry).all() {
        for name in &expansion.names {
            entries.push(RegisteredPlaceholder {
                id: format!("{}_{}", expansion.namespace, name),
                description: String::new(),
                namespace: expansion.namespace.clone(),
                source: expansion.source.clone(),
            });
        }
    }
    entries.sort_by(|left, right| left.id.cmp(&right.id));
    entries.dedup_by(|left, right| left.id == right.id);
    entries
}

/// Returns up to `limit` ids matching lowercase `prefix` and the source for
/// each expansion. Builtins have no expansion source.
pub fn suggest_placeholders(prefix: &str, limit: usize) -> Vec<(String, Option<String>)> {
    let mut entries: Vec<(String, Option<String>)> = builtins::BUILTINS
        .iter()
        .filter(|builtin| builtin.id.starts_with(prefix))
        .map(|builtin| (builtin.id.to_owned(), None))
        .collect();

    for expansion in lock(&state().registry).all() {
        let namespace = expansion.namespace.as_str();
        let name_prefix = if prefix.is_empty() || namespace.starts_with(prefix) {
            ""
        } else if prefix.len() > namespace.len()
            && prefix.starts_with(namespace)
            && prefix.as_bytes()[namespace.len()] == b'_'
        {
            &prefix[namespace.len() + 1..]
        } else {
            continue;
        };
        for name in &expansion.names {
            if name.starts_with(name_prefix) {
                entries.push((
                    format!("{namespace}_{name}"),
                    Some(expansion.source.clone()),
                ));
            }
        }
    }

    entries.sort_by(|left, right| left.0.cmp(&right.0));
    entries.dedup_by(|left, right| left.0 == right.0);
    entries.truncate(limit);
    entries
}

/// One line per registered expansion, for `/pie`.
pub fn expansion_summary() -> Vec<String> {
    expansion_summary_for(&ENGLISH)
}

pub(crate) fn expansion_summary_for(lang: &Language) -> Vec<String> {
    // Release the registry lock before calling Pumpkin's translation API.
    let expansions: Vec<_> = lock(&state().registry).all().cloned().collect();
    expansions
        .into_iter()
        .map(|expansion| {
            let names = if expansion.names.is_empty() {
                lang.text("help.wildcard")
            } else {
                expansion.names.into_iter().collect::<Vec<_>>().join(", ")
            };
            lang.format(
                "help.expansion",
                &[
                    ("namespace", &expansion.namespace),
                    ("source", &expansion.source),
                    ("names", &names),
                ],
            )
        })
        .collect()
}

/// Handles one decoded request and returns the encoded wire response.
async fn handle(sender: &str, request: Request) -> Vec<u8> {
    let response = match request {
        Request::Ping => Response::success(Success::Ping {
            protocol: pumpkin_pie::PROTOCOL_VERSION,
            name: pumpkin_pie::PROVIDER.to_string(),
            version: VERSION.to_string(),
            placeholders: builtins::count(),
            expansions: lock(&state().registry).len(),
        }),
        Request::GetRegisteredPlaceholders => Response::success(Success::Registered {
            placeholders: registered(),
        }),
        Request::RegisterExpansion {
            namespace,
            placeholders,
            cache,
        } => {
            forget(sender);
            let claimed = {
                let mut registry = lock(&state().registry);
                registry
                    .add(&namespace, sender, placeholders, cache)
                    .cloned()
            };
            match claimed {
                Ok(expansion) => Response::success(Success::RegisteredExpansion {
                    namespace: expansion.namespace,
                    placeholders: expansion.names.into_iter().collect(),
                    cache: expansion.cache,
                }),
                Err(error) => Response::from_error(error),
            }
        }
        Request::UnregisterExpansion => {
            let namespaces = lock(&state().registry).drop_source(sender);
            for namespace in &namespaces {
                info!("{sender} released {namespace}");
            }
            forget(sender);
            Response::success(Success::Unregistered { namespaces })
        }
        Request::SetPlaceholders { text, viewer, .. } => {
            if let Err(error) = check_text(&text) {
                return encode_response(&Response::from_error(error));
            }
            match try_resolve_line(viewer.as_deref(), &text).await {
                Ok(line) => Response::success(Success::Resolved(line)),
                Err(error) => Response::from_error(error),
            }
        }
        Request::SetPlaceholdersBatch { requests } => {
            if requests.len() > MAX_BATCH_LINES {
                return encode_response(&Response::failure(format!(
                    "at most {MAX_BATCH_LINES} lines per batch"
                )));
            }
            let server = server();
            return match resolve_batch(
                &requests,
                |name| server.get_player_by_name(name),
                async |viewer_name, viewer, text| {
                    try_resolve_line_with_viewer(viewer_name, viewer, text).await
                },
                MAX_MESSAGE_BYTES,
            )
            .await
            {
                Ok(bytes) => bytes,
                Err(response) => encode_response(&response),
            };
        }
        Request::GetPlaceholderValue {
            id,
            viewer,
            argument,
        } => {
            if id.len() > MAX_ID_LENGTH {
                return encode_response(&Response::from_error(ProtocolError::TooLong {
                    field: "id".to_string(),
                    limit: MAX_ID_LENGTH,
                }));
            }
            let budget = Cell::new(MAX_CALLBACKS_PER_LINE);
            let viewer_key = viewer.clone().unwrap_or_default();
            let resolved = viewer
                .as_deref()
                .and_then(|name| server().get_player_by_name(name));
            match resolve_one(
                resolved.as_ref(),
                &viewer_key,
                &id,
                argument.as_deref(),
                &budget,
            )
            .await
            {
                Some(value) => Response::success(Success::Value {
                    known: true,
                    value: Some(value),
                }),
                None => Response::success(Success::Value {
                    known: false,
                    value: None,
                }),
            }
        }
        Request::OnRequest { .. } => Response::failure("the provider does not provide expansions"),
    };
    encode_response(&response)
}

/// The reserved namespace a built in belongs to.
fn namespace_of(id: &str) -> &str {
    id.split_once('_').map_or(id, |(namespace, _)| namespace)
}

fn check_text(text: &str) -> Result<(), ProtocolError> {
    if text.len() > MAX_TEXT_LENGTH {
        return Err(ProtocolError::TooLong {
            field: "text".to_string(),
            limit: MAX_TEXT_LENGTH,
        });
    }
    Ok(())
}

async fn resolve_batch<V>(
    requests: &[pumpkin_pie::protocol::Line],
    mut lookup_viewer: impl FnMut(&str) -> Option<V>,
    mut resolve: impl AsyncFnMut(Option<&str>, Option<&V>, &str) -> Result<ResolvedLine, ProtocolError>,
    limit: usize,
) -> Result<Vec<u8>, Response> {
    for line in requests {
        if let Err(error) = check_text(&line.text) {
            return Err(Response::from_error(error));
        }
    }
    let capacity_hint = 64usize.saturating_add(requests.len().saturating_mul(48));
    let mut encoder = BatchEncoder::new(limit, capacity_hint).map_err(Response::from_error)?;
    let mut viewers: HashMap<&str, Option<V>> = HashMap::new();
    for line in requests {
        if !line.text.as_bytes().contains(&b'%') {
            encoder
                .push_parts(&line.text, &[])
                .map_err(Response::from_error)?;
            continue;
        }
        let viewer_name = line.viewer.as_deref();
        let viewer = viewer_name.and_then(|name| {
            viewers
                .entry(name)
                .or_insert_with(|| lookup_viewer(name))
                .as_ref()
        });
        let result = resolve(viewer_name, viewer, &line.text)
            .await
            .map_err(Response::from_error)?;
        encoder.push(&result).map_err(Response::from_error)?;
    }
    encoder.finish().map_err(Response::from_error)
}

fn encode_response(response: &Response) -> Vec<u8> {
    encode(response).unwrap_or_else(|_| {
        // This fixed error is always below the protocol limit.
        br#"{"ok":false,"error":"response is too large"}"#.to_vec()
    })
}

/// Drops anything cached for `sender`, which a re-register invalidates.
fn forget(sender: &str) {
    lock(&state().cache).retain_source_not(sender);
}

/// Asks the plugin that owns an expansion for one of its placeholders.
async fn ask_expansion(source: &str, request: &Request) -> Option<String> {
    let bytes = encode(request).ok()?;
    let reply = match pumpkin_plugin_api::ipc::send_ipc_message(source.to_owned(), bytes).await {
        Ok(Ok(reply)) => reply,
        Ok(Err(message)) => {
            warn!("{source} refused an on_request: {message}");
            return None;
        }
        Err(()) => {
            warn!("{source} did not answer an on_request");
            return None;
        }
    };
    match pumpkin_pie::protocol::decode_response(&reply)
        .ok()?
        .into_success()
    {
        Ok(Success::OnRequest { value }) => value,
        Ok(_) => {
            warn!("{source} answered an on_request with the wrong response");
            None
        }
        Err(message) => {
            warn!("{source} failed an on_request: {message}");
            None
        }
    }
}

pub struct PumpkinPie;

impl Plugin for PumpkinPie {
    fn new() -> Self {
        Self
    }

    fn metadata(&self) -> PluginMetadata {
        PluginMetadata {
            name: pumpkin_pie::PROVIDER.to_string(),
            version: VERSION.to_string(),
            authors: vec!["Rennex".to_string()],
            description: "Placeholder provider that other Pumpkin plugins resolve through"
                .to_string(),
            dependencies: Vec::new(),
            permissions: vec![
                permissions::FS_READ_DATA.into(),
                permissions::FS_WRITE_DATA.into(),
            ],
        }
    }

    async fn on_load(&self, context: Context) -> Result<()> {
        crate::language::install(&context.get_data_folder())?;
        let _ = state().server.set(context.get_server());
        crate::command::register(context).await;
        info!(
            "PumpkinPIE {VERSION} ready with {} built in placeholders",
            builtins::count()
        );
        Ok(())
    }

    async fn on_unload(&self, _context: Context) -> Result<()> {
        info!("PumpkinPIE unloaded");
        Ok(())
    }

    async fn handle_ipc_message(
        &self,
        sender: PluginId,
        message: IpcMessage,
    ) -> std::result::Result<IpcMessage, String> {
        let request = match decode_request(&message) {
            Ok(request) => request,
            Err(error) => {
                return Ok(encode(&Response::from_error(error)).unwrap_or_default());
            }
        };
        let bytes = handle(&sender, request).await;
        Ok(bytes)
    }
}

register_plugin!(PumpkinPie);

#[cfg(test)]
mod tests {
    use super::*;
    use pumpkin_pie::protocol::{Cache, Line, decode_response};

    fn run_ready<T>(future: impl std::future::Future<Output = T>) -> T {
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        match std::pin::pin!(future).poll(&mut context) {
            std::task::Poll::Ready(value) => value,
            std::task::Poll::Pending => panic!("test resolver suspended"),
        }
    }

    #[test]
    fn cache_distinguishes_arguments_and_negative_values() {
        let mut cache = ExpansionCache::new();
        let now = Instant::now();
        let ttl = Duration::from_secs(10);
        for (arg, value) in [
            (None, Some("none")),
            (Some(""), None),
            (Some("gold"), Some("10")),
            (Some("silver"), Some("50")),
        ] {
            cache_insert(
                &mut cache,
                cache_key("exp", "Steve", "RANKS_value", arg),
                value.map(str::to_string),
                ttl,
                now,
                10,
                1000,
            );
        }
        for (arg, value) in [
            (None, Some("none")),
            (Some(""), None),
            (Some("gold"), Some("10")),
            (Some("silver"), Some("50")),
        ] {
            assert_eq!(
                cache_get(
                    &mut cache,
                    &cache_key("exp", "Steve", "ranks_value", arg),
                    now
                ),
                Some(value.map(str::to_string))
            );
        }
    }

    #[test]
    fn cache_evicts_expired_and_oldest_entries_and_limits_bytes() {
        let mut cache = ExpansionCache::new();
        let now = Instant::now();
        let ttl = Duration::from_secs(2);
        let a = cache_key("s", "", "a", None);
        let b = cache_key("s", "", "b", None);
        let c = cache_key("s", "", "c", None);
        cache_insert(&mut cache, a.clone(), Some("x".into()), ttl, now, 2, 100);
        cache_insert(
            &mut cache,
            b.clone(),
            None,
            ttl,
            now + Duration::from_millis(1),
            2,
            100,
        );
        cache_insert(
            &mut cache,
            c.clone(),
            None,
            ttl,
            now + Duration::from_millis(2),
            2,
            100,
        );
        assert!(!cache.contains_key(&a));
        assert!(cache.contains_key(&b));
        cache_insert(
            &mut cache,
            a.clone(),
            None,
            ttl,
            now + ttl + Duration::from_millis(2),
            2,
            100,
        );
        assert!(!cache.contains_key(&c));
        assert_eq!(
            cache_get(&mut cache, &b, now + ttl + Duration::from_millis(1)),
            None
        );
        cache_insert(
            &mut cache,
            b.clone(),
            Some("too large".into()),
            ttl,
            now + ttl,
            2,
            3,
        );
        assert!(!cache.contains_key(&b));
    }

    #[test]
    fn cache_evicts_old_entries_to_fit_byte_budget() {
        let mut cache = ExpansionCache::new();
        let now = Instant::now();
        let ttl = Duration::from_secs(5);
        let a = cache_key("s", "", "a", None);
        let b = cache_key("s", "", "b", None);
        cache_insert(&mut cache, a.clone(), Some("123".into()), ttl, now, 10, 7);
        cache_insert(
            &mut cache,
            b.clone(),
            Some("456".into()),
            ttl,
            now + Duration::from_millis(1),
            10,
            7,
        );
        assert!(!cache.contains_key(&a));
        assert!(cache.contains_key(&b));
    }

    #[test]
    fn cache_removes_an_expired_entry_on_lookup() {
        let mut cache = ExpansionCache::new();
        let now = Instant::now();
        let ttl = Duration::from_secs(1);
        let key = cache_key("s", "viewer", "s_value", None);
        cache_insert(&mut cache, key.clone(), None, ttl, now, 2, 100);
        assert_eq!(cache_get(&mut cache, &key, now), Some(None));
        assert_eq!(cache_get(&mut cache, &key, now + ttl), None);
        assert!(!cache.contains_key(&key));
    }

    #[test]
    fn callback_uses_registered_normalized_namespace() {
        let mut registry = Registry::new();
        let expansion = registry.add("Ranks", "source", [], Cache::Never).unwrap();
        let request = callback_request(expansion, "RANKS_Prefix", None, None).unwrap();
        assert!(
            matches!(request, Request::OnRequest { namespace, name, id, .. } if namespace == "ranks" && name == "prefix" && id == "RANKS_Prefix")
        );
    }

    #[test]
    fn cache_tracks_used_bytes_accurately_across_overwrite_expiry_eviction_and_forget() {
        let mut cache = ExpansionCache::new();
        let now = Instant::now();
        let ttl = Duration::from_secs(5);
        let a = cache_key("alpha", "Steve", "alpha_a", None);
        let b = cache_key("alpha", "Steve", "alpha_b", Some("arg"));
        let c = cache_key("beta", "Alex", "beta_c", None);

        let a1 = Some("one".to_string());
        let a2 = Some("longer_value".to_string());
        let b_val = Some("bb".to_string());
        let c_val = Some("ccc".to_string());

        cache_insert(&mut cache, a.clone(), a1.clone(), ttl, now, 10, 1000);
        assert_eq!(cache.used_bytes(), entry_size(&a, &a1));

        // Overwrite replaces byte count cleanly.
        cache_insert(&mut cache, a.clone(), a2.clone(), ttl, now, 10, 1000);
        assert_eq!(cache.used_bytes(), entry_size(&a, &a2));
        assert_eq!(cache.len(), 1);

        cache_insert(
            &mut cache,
            b.clone(),
            b_val.clone(),
            Duration::from_secs(1),
            now,
            10,
            1000,
        );
        cache_insert(&mut cache, c.clone(), c_val.clone(), ttl, now, 10, 1000);
        assert_eq!(
            cache.used_bytes(),
            entry_size(&a, &a2) + entry_size(&b, &b_val) + entry_size(&c, &c_val)
        );

        // Lazy expiry on lookup frees bytes.
        assert_eq!(
            cache_get(&mut cache, &b, now + Duration::from_secs(1)),
            None
        );
        assert_eq!(
            cache.used_bytes(),
            entry_size(&a, &a2) + entry_size(&c, &c_val)
        );

        // Forgetting a source drops only its entries and decrements bytes.
        cache.retain_source_not("alpha");
        assert!(!cache.contains_key(&a));
        assert!(cache.contains_key(&c));
        assert_eq!(cache.used_bytes(), entry_size(&c, &c_val));
    }

    #[test]
    fn cache_evicts_fifo_past_capacity_and_prunes_periodically() {
        let mut cache = ExpansionCache::new();
        let now = Instant::now();
        let ttl = Duration::from_secs(10);
        let max_entries = 16;
        let mut expected_bytes = 0usize;

        for i in 0..(CACHE_PRUNE_INTERVAL + 20) {
            let key = cache_key("s", "v", &format!("s_{i}"), None);
            let value = Some(format!("v{i}"));
            let size = entry_size(&key, &value);
            cache_insert(
                &mut cache,
                key,
                value,
                ttl,
                now + Duration::from_millis(i as u64),
                max_entries,
                100_000,
            );
            assert!(cache.len() <= max_entries);
            expected_bytes = size;
        }
        assert_eq!(cache.len(), max_entries);
        // The last entry is retained and the first entry was evicted.
        assert!(!cache.contains_key(&cache_key("s", "v", "s_0", None)));
        let last = cache_key("s", "v", &format!("s_{}", CACHE_PRUNE_INTERVAL + 19), None);
        assert!(cache.contains_key(&last));
        assert!(cache.used_bytes() >= expected_bytes);
    }

    #[test]
    fn batch_rejects_oversized_middle_line_before_resolving() {
        let lines = vec![
            Line {
                viewer: Some("a".into()),
                text: "%first%".into(),
            },
            Line {
                viewer: Some("b".into()),
                text: "x".repeat(MAX_TEXT_LENGTH + 1),
            },
            Line {
                viewer: Some("c".into()),
                text: "%last%".into(),
            },
        ];
        let mut calls = 0;
        let response = run_ready(resolve_batch(
            &lines,
            |_| Some(()),
            async |_, _, _| {
                calls += 1;
                unreachable!()
            },
            MAX_MESSAGE_BYTES,
        ))
        .expect_err("expected failure response");
        assert!(!response.ok);
        assert_eq!(calls, 0);
        assert!(!decode_response(&encode_response(&response)).unwrap().ok);
    }

    #[test]
    fn valid_batch_preserves_viewer_order_and_cardinality() {
        let lines: Vec<Line> = ["a", "b", "c"]
            .into_iter()
            .map(|name| Line {
                viewer: Some(name.into()),
                text: "%x%".into(),
            })
            .collect();
        let bytes = run_ready(resolve_batch(
            &lines,
            |name| Some(name.to_owned()),
            async |_, viewer, _| {
                Ok(ResolvedLine {
                    text: viewer.cloned().unwrap(),
                    unresolved: vec![],
                })
            },
            MAX_MESSAGE_BYTES,
        ))
        .expect("expected encoded batch");
        let Success::ResolvedBatch { results } =
            decode_response(&bytes).unwrap().into_success().unwrap()
        else {
            panic!("expected batch");
        };
        assert_eq!(
            results
                .iter()
                .map(|line| line.text.as_str())
                .collect::<Vec<_>>(),
            ["a", "b", "c"]
        );
        // Output matches standard Response encoding byte-for-byte.
        let reference = encode(&Response::success(Success::ResolvedBatch { results })).unwrap();
        assert_eq!(bytes, reference);
    }

    #[test]
    fn batch_fast_paths_plain_lines_and_caches_viewer_lookups() {
        let lines = vec![
            Line {
                viewer: Some("Steve".into()),
                text: "plain text".into(),
            },
            Line {
                viewer: Some("Steve".into()),
                text: "%a%".into(),
            },
            Line {
                viewer: Some("Steve".into()),
                text: "%b%".into(),
            },
            Line {
                viewer: Some("Alex".into()),
                text: "also plain".into(),
            },
            Line {
                viewer: Some("Steve".into()),
                text: "%c%".into(),
            },
            Line {
                viewer: Some("Alex".into()),
                text: "%d%".into(),
            },
        ];
        let mut lookups = 0usize;
        let mut resolves = 0usize;
        let bytes = run_ready(resolve_batch(
            &lines,
            |name| {
                lookups += 1;
                Some(name.to_owned())
            },
            async |_, viewer, text| {
                resolves += 1;
                Ok(ResolvedLine {
                    text: format!("{}:{text}", viewer.map(String::as_str).unwrap_or("-")),
                    unresolved: vec![],
                })
            },
            MAX_MESSAGE_BYTES,
        ))
        .expect("expected encoded batch");

        assert_eq!(lookups, 2, "expected one host lookup per distinct viewer");
        assert_eq!(resolves, 4, "plain lines must bypass resolution");
        let Success::ResolvedBatch { results } =
            decode_response(&bytes).unwrap().into_success().unwrap()
        else {
            panic!("expected batch");
        };
        assert_eq!(
            results
                .iter()
                .map(|line| line.text.as_str())
                .collect::<Vec<_>>(),
            [
                "plain text",
                "Steve:%a%",
                "Steve:%b%",
                "also plain",
                "Steve:%c%",
                "Alex:%d%",
            ]
        );
    }

    #[test]
    fn batch_limits_aggregate_encoded_size_and_returns_valid_failure() {
        let lines = vec![
            Line {
                viewer: None,
                text: "%x%".into(),
            };
            3
        ];
        let response = run_ready(resolve_batch(
            &lines,
            |_| Some(()),
            async |_, _, _| {
                Ok(ResolvedLine {
                    text: "\"".repeat(20),
                    unresolved: vec![],
                })
            },
            150,
        ))
        .expect_err("expected failure response");
        assert!(!response.ok);
        assert!(!decode_response(&encode_response(&response)).unwrap().ok);
        let oversized = Response::success(Success::Value {
            known: true,
            value: Some("x".repeat(MAX_MESSAGE_BYTES)),
        });
        assert!(!decode_response(&encode_response(&oversized)).unwrap().ok);
    }
}
