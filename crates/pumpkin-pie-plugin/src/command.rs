//! The `/pie` command, for checking a config by hand.

use std::path::PathBuf;

use pumpkin_plugin_api::command::{
    Arg, ArgumentType, Command, CommandError, CommandNode, CommandSender, CommandSuggestion,
    CommandSuggestions, ConsumedArgs, StringType, SuggestionRequest,
};
use pumpkin_plugin_api::commands::{CommandHandler, CommandSuggestionHandler};
use pumpkin_plugin_api::permission::{Permission, PermissionDefault, PermissionLevel};
use pumpkin_plugin_api::text::{NamedColor, TextComponent};
use pumpkin_plugin_api::{Context, Server};
use tracing::warn;

use pumpkin_pie::builtins;
use pumpkin_pie::protocol::{MAX_MESSAGE_BYTES, ProtocolError};

use crate::language::{self, ENGLISH, Language};
use crate::plugin;

/// Permission required by `/pie`.
///
/// It has to be namespaced with the provider's exact plugin name, because
/// `Context::register_permission` refuses any other namespace and a node that
/// was never registered denies everyone, operators included.
pub const USE_PERMISSION: &str = "PumpkinPIE:use";
const RELOAD_PERMISSION: &str = "PumpkinPIE:reload";

/// The permission node `/pie` is gated on.
#[must_use]
pub const fn use_permission() -> &'static str {
    USE_PERMISSION
}

/// Most completions offered at once.
const MAX_SUGGESTIONS: usize = 20;

/// Registers `/pie` and its permissions.
pub async fn register(context: Context) {
    for (node, key, level) in [
        (USE_PERMISSION, "permission.use", PermissionLevel::Two),
        (
            RELOAD_PERMISSION,
            "permission.reload",
            PermissionLevel::Three,
        ),
    ] {
        if let Err(error) = context.register_permission(&Permission {
            node: node.to_owned(),
            description: ENGLISH.text(key),
            default: PermissionDefault::Op(level),
            children: Vec::new(),
        }) {
            warn!("could not register {node}: {error}");
        }
    }

    let dir = PathBuf::from(context.get_data_folder()).join("lang");
    context
        .register_command(root(dir), USE_PERMISSION.to_owned())
        .await;
}

fn root(dir: PathBuf) -> Command {
    Command::new(&["pie".to_string()], &ENGLISH.text("command.pie"))
        .execute(PieCommand)
        .then(
            CommandNode::literal("parse")
                .execute(PieCommand)
                .suggest(PieSuggestions)
                .then(
                    CommandNode::argument("text", &ArgumentType::String(StringType::Greedy))
                        .execute(PieCommand)
                        .suggest(PieSuggestions),
                ),
        )
        .then(
            CommandNode::literal("expansions")
                .execute(PieCommand)
                .suggest(PieSuggestions),
        )
        .then(CommandNode::literal("reload").execute(ReloadLanguages(dir)))
}

struct ReloadLanguages(PathBuf);

impl CommandHandler for ReloadLanguages {
    async fn handle(
        &self,
        sender: CommandSender,
        _server: Server,
        _args: ConsumedArgs,
    ) -> Result<i32, CommandError> {
        let lang = Language::for_sender(&sender);
        let failed = |key| CommandError::CommandFailed(TextComponent::text(&lang.text(key)));
        if !sender.has_permission(RELOAD_PERMISSION.to_owned()).await {
            return Err(failed("error.permission_denied"));
        }
        let count = language::reload(&self.0).map_err(|error| {
            warn!("cannot reload language packs: {error}");
            failed("reload.failed")
        })?;
        let message = lang.format("reload.success", &[("count", &count.to_string())]);
        sender.send_message(TextComponent::text(&message).color_named(NamedColor::Green));
        Ok(1)
    }
}

struct PieCommand;

impl CommandHandler for PieCommand {
    async fn handle(
        &self,
        sender: CommandSender,
        _server: Server,
        args: ConsumedArgs,
    ) -> std::result::Result<i32, CommandError> {
        let requested = match args.get_value("text") {
            Arg::Simple(value) | Arg::Msg(value) => value,
            _ => String::new(),
        };
        let lang = Language::for_sender(&sender);
        if requested.is_empty() {
            return help(&sender, &lang);
        }

        let viewer = sender.as_player().map(|player| player.get_name());
        let line = match plugin::try_resolve_line(viewer.as_deref(), &requested).await {
            Ok(line) => line,
            Err(error) => {
                let message = match error {
                    ProtocolError::TooLarge => lang.format(
                        "parse.too_large",
                        &[("limit", &MAX_MESSAGE_BYTES.to_string())],
                    ),
                    _ => lang.text("parse.failed"),
                };
                sender.send_error(TextComponent::text(&message).color_named(NamedColor::Red));
                return Ok(1);
            }
        };
        sender.send_message(TextComponent::text(&line.text));

        if !line.unresolved.is_empty() {
            let note = TextComponent::text(
                &lang.format("parse.unresolved", &[("ids", &line.unresolved.join(", "))]),
            );
            sender.send_error(note.color_named(NamedColor::Red));
        }
        Ok(i32::try_from(line.unresolved.len()).unwrap_or(i32::MAX))
    }
}

fn help(sender: &CommandSender, lang: &Language) -> std::result::Result<i32, CommandError> {
    sender.send_message(TextComponent::text(&lang.text("help.usage")));
    for builtin in builtins::BUILTINS {
        sender.send_message(TextComponent::text(&lang.format(
            "help.builtin",
            &[
                ("id", builtin.id),
                ("description", &lang.builtin(builtin.id)),
            ],
        )));
    }
    for entry in plugin::expansion_summary_for(lang) {
        sender.send_message(TextComponent::text(&entry));
    }
    Ok(0)
}

struct PieSuggestions;

impl CommandSuggestionHandler for PieSuggestions {
    async fn suggest(
        &self,
        sender: CommandSender,
        _server: Server,
        request: SuggestionRequest,
    ) -> CommandSuggestions {
        let cursor = (request.cursor as usize).min(request.input.len());
        let typed = &request.input[..cursor];
        let start = typed.rfind('%').map_or(typed.len(), |index| index + 1);
        let prefix = typed[start..].to_ascii_lowercase();

        let lang = Language::for_sender(&sender);
        let values = plugin::registered()
            .into_iter()
            .filter(|entry| entry.id.starts_with(&prefix))
            .take(MAX_SUGGESTIONS)
            .map(|entry| {
                let description = if entry.source == pumpkin_pie::PROVIDER {
                    lang.builtin(&entry.id)
                } else {
                    lang.format("suggestion.expansion", &[("source", &entry.source)])
                };
                CommandSuggestion {
                    value: format!("%{}%", entry.id),
                    tooltip: Some(TextComponent::text(&description)),
                }
            })
            .collect();

        CommandSuggestions {
            start: start as u32,
            length: prefix.len() as u32,
            values,
        }
    }
}
/// Both of these mistakes produced the same symptom in game: `/pie` reported
/// "Unknown command", which is what a client shows for a command the player may
/// not use, and the log stayed clean.
#[cfg(test)]
mod tests {
    use super::USE_PERMISSION;
    use pumpkin_pie::PROVIDER;

    #[test]
    fn the_permission_node_is_namespaced_with_the_plugin_name() {
        // `Context::register_permission` rejects a node that does not start with
        // `{plugin name}:`, compared case sensitively.
        assert!(
            USE_PERMISSION.starts_with(&format!("{PROVIDER}:")),
            "{USE_PERMISSION:?} must start with {PROVIDER:?}: or register_permission refuses it"
        );
        assert!(
            USE_PERMISSION.len() > PROVIDER.len() + 1,
            "{USE_PERMISSION:?} needs a key after the colon"
        );
    }

    #[test]
    fn the_metadata_name_matches_the_permission_namespace() {
        // The check above only holds if the plugin's own name is what the node
        // is built from, so pin the pair together.
        assert_eq!(PROVIDER, "PumpkinPIE");
        assert_eq!(USE_PERMISSION, "PumpkinPIE:use");
    }
}
