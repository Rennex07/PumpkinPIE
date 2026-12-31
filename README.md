# PumpkinPIE

**P**laceholder **I**ntegration **E**ngine for [Pumpkin](https://github.com/Pumpkin-MC/Pumpkin),
modelled on [PlaceholderAPI](https://github.com/PlaceholderAPI/PlaceholderAPI). No code is copied
from it, and the protocol here is its own thing rather than a port.

It answers `%player_name%`, `%player_ping%`, `%server_online%` and friends, and lets other plugins
add their own placeholders by registering an expansion.

```
%player_ping%ms  %player_name%  %server_online%/%server_max_players%
```

## Documentation

Pick the one you need. Each page stands on its own.

| I want to... | Read |
| --- | --- |
| **Ask** for placeholders in my plugin | [docs/consuming.md](docs/consuming.md) |
| **Provide** placeholders to other plugins | [docs/expansions.md](docs/expansions.md) |
| Implement a client in **another language** | [docs/protocol.md](docs/protocol.md) |
| Know **why it works this way** | [docs/design.md](docs/design.md) |
| **Build, test, contribute** | [CONTRIBUTING.md](CONTRIBUTING.md) |
| See **what was verified, per version** | [CHANGELOG.md](CHANGELOG.md) |

The two plugin pages meet in the middle, and a third party can join either side later without
either of them changing:

```
your plugin  ->  PumpkinPIE  ->  whichever plugin registered the namespace
  "%ranks_prefix%"      "Admin"
```

PumpkinPIE is the middleman. It answers the `player`, `server` and `pie` placeholders itself and
asks the owner of a namespace for anything else, so a tab list, a scoreboard, a ranks plugin and an
economy plugin can each be written by someone who never met.

The short version of the first two, with the parts you fill in yourself marked. Note the table
order, which is load-bearing:

```toml
# Without this your crate builds as a library and produces no component at all,
# so the server silently ignores it. This is the single most common way a
# Pumpkin plugin fails to load.
[lib]
crate-type = ["cdylib"]

[dependencies]
pumpkin-pie = { git = "https://github.com/Rennex07/PumpkinPIE" }

# Use the SDK from the Pumpkin 0.3.0 release commit.
pumpkin-plugin-api = { git = "https://github.com/Pumpkin-MC/Pumpkin", rev = "6f6321a824462476d958f854b29c11bf005e6993" }
tracing = "0.1"
```

Build it with the wasm target, and the `.wasm` lands in your server's `plugins/`:

```bash
rustup target add wasm32-wasip3
cargo build --release --target wasm32-wasip3
# -> target/wasm32-wasip3/release/<your-crate-name>.wasm, into plugins/
```

An unsigned `.wasm` logs a warning about untrusted sources. That is advisory — the plugin loads.

```rust
use pumpkin_pie::PieClient;

let pie = PieClient::new();
// Inside `Plugin` methods, the `?` needs spelling out, because the trait's
// `Result` carries a `String` and there is no `From<PieError>` for one.
let line = pie.set_placeholders(Some("Steve"), "%player_ping%ms").await.map_err(|e| e.to_string())?;
tracing::info!("{}", line.text);
```

**Depend on `pumpkin-pie` only.** Every Pumpkin plugin exports a symbol called `init-plugin`, so
linking both crates fails to compile. See [docs/design.md](docs/design.md#why-two-crates).

Full setup, including the exact version to pin: [docs/consuming.md](docs/consuming.md#setup).

## Rules worth knowing before anything else

- **A placeholder is `%namespace_name%`.** The namespace is everything before the *first*
  underscore, so `%luckperms_prefix%` belongs to whoever registered `luckperms`. A namespace may
  therefore not contain an underscore.
- **`player`, `server` and `pie` are reserved.** The provider answers them and an expansion cannot
  claim them.
- **Ids are case insensitive.** `%Player_Ping%` and `%player_ping%` are the same placeholder.
- **A placeholder nobody can resolve is left in the text as written.** Not an error, not an empty
  string. This includes a player placeholder resolved with no viewer.
- **There is no escape for `%`.** `%%player_name%%` resolves to `%Steve%`, same as in Java.
- **One call per line, not per placeholder.** Every placeholder the provider cannot answer itself
  costs a round trip, so resolve a whole line at once. A placeholder repeated within one line is
  resolved once.

## Install

### From a release

Download `pumpkin_pie_plugin.wasm` from the
[releases page](https://github.com/Rennex07/PumpkinPIE/releases) and drop it into your Pumpkin
server's `plugins/` folder. Approve access to the plugin's data directory for language packs.
For an unattended server, add these permissions to the PumpkinPIE entry in `pumpkin.toml`.

```toml
[plugins.overrides.PumpkinPIE]
allowed_permissions = ["fs.read.data", "fs.write.data"]
```

On startup, look for this message in the server log.

```
[INFO] PumpkinPIE 2.0.0 ready with 30 built in placeholders
```

This build targets Pumpkin 0.3.0 with the v0.2 plugin API and WASIp3.

### From source

Clone the repository and fetch its locked dependencies:

```bash
git clone https://github.com/Rennex07/PumpkinPIE.git
```

Use the pinned Rust 1.100.0 toolchain. The component requires a Pumpkin runtime
with WASIp3 support as well as the matching plugin WIT.

```bash
rustup target add wasm32-wasip3
cargo fetch --locked
cargo build --locked --offline --release --target wasm32-wasip3
```

Copy `target/wasm32-wasip3/release/pumpkin_pie_plugin.wasm` into your Pumpkin server's `plugins/`
folder.

Then, in game, as an operator of level 2 or above:

```
/pie parse %player_name% has %player_ping% ms
```

## Built in placeholders

| Placeholder | Example | Notes |
| :-- | :-- | :-- |
| `%player_name%` | `Steve` | |
| `%player_uuid%` | `069a79f4-...` | |
| `%player_ip%` | `127.0.0.1` | |
| `%player_ping%` | `42` | Milliseconds |
| `%player_gamemode%` | `creative` | |
| `%player_team%` | `red` | Scoreboard team |
| `%player_health%` | `6.5` | |
| `%player_max_health%` | `20` | |
| `%player_has_permission%` | `true` | Takes an argument, see [below](#arguments) |
| `%server_online%` | `5` | |
| `%server_max_players%` | `20` | |
| `%server_tps%` | Server ticks per second | |
| `%server_mspt%` | Mean milliseconds per tick | |
| `%player_world%` | Viewer world name | |
| `%player_dimension%` | Viewer dimension identifier | |
| `%player_x%` | Viewer X coordinate | |
| `%player_y%` | Viewer Y coordinate | |
| `%player_z%` | Viewer Z coordinate | |
| `%player_biome%` | Viewer biome | |
| `%player_client_edition%` | Viewer client edition | |
| `%player_food_level%` | Viewer hunger level | |
| `%player_saturation%` | Viewer food saturation | |
| `%player_xp_level%` | Viewer experience level | |
| `%player_xp_points%` | Viewer total experience points | |
| `%player_xp_progress%` | Viewer experience progress (0 to 1) | |
| `%player_deaths%` | Viewer deaths | |
| `%player_mob_kills%` | Viewer mob kills | |
| `%player_kills%` | Viewer kills | |
| `%player_playtime%` | Viewer play time in ticks | |
| `%player_advancement_done:minecraft:story/mine_stone%` | Whether the specified advancement is complete | |

**Player placeholders need a viewer.** With no viewer they are left in the text as written and
listed in `unresolved`, exactly like an unknown placeholder — so `%player_name%` resolved without a
viewer comes back as the literal `%player_name%`, not an empty string. If you need one line to work
both globally and per player, resolve it per player.

The list is deliberately short, and a placeholder earns a place here only when it is **vanilla state
a third party has no better source for**. [docs/design.md](docs/design.md#why-so-few-built-ins)
covers what that leaves out and why, including the two that need a change upstream to add.

### Arguments

A placeholder can take one argument, written after a colon:

```
%player_has_permission:PumpkinPIE:use%
```

An argument may contain letters, digits and `_ . - : /`. The usual way to pass one is by writing it
in the text for `set_placeholders`.

The Rust `get_placeholder_value` cannot: it takes an id and has no argument parameter, so asking it
for `player_has_permission` always reports `known: false`. That is a limitation of the client, not
of the protocol — the wire format carries an `argument` field, which
[docs/protocol.md](docs/protocol.md#get_placeholder_value) documents.

## Commands

All commands need the `PumpkinPIE:use` permission, which is granted to **op level 2 and above** by
default. The node is registered when the plugin loads rather than declared in its metadata, so it
does not show up in a permissions listing.

The node has to be namespaced with the plugin's exact name. `PumpkinPIE:use`, case-sensitive —
`pumpkin-pie:use` is refused, and a node that was never registered denies the command to *everyone*,
operators included.

| Command | What it does |
| :-- | :-- |
| `/pie parse <text>` | Resolves `<text>` and prints the result |
| `/pie` | Prints the usage line and every placeholder |
| `/pie expansions` | Lists registered expansions and who owns them |
| `/pie reload` | Rescans language packs. Also requires `PumpkinPIE:reload` (op level 3 by default) |

`/pie parse` reports what it could not resolve as a **red error line** and returns a non-zero
result, so it doubles as a way to check a config. Tab completion offers `%id%` values, up to 20 at
a time.

## Language packs

PumpkinPIE uses Pumpkin's i18n API for help, expansion summaries, completion tooltips and
command errors. Players can switch client languages without reconnecting. The console uses
English. Placeholder IDs, resolved text and the IPC protocol stay unchanged.

At startup, PumpkinPIE creates missing [English](assets/lang/en_us.json) and
[Simplified Chinese](assets/lang/zh_cn.json) templates in `plugins/data/PumpkinPIE/lang/`.
It preserves existing files. To add a language, copy a template or create a partial file
such as `fr.json` in that directory.

```json
{
  "builtin.player_name": "Nom du joueur",
  "parse.unresolved": "Paramètres non résolus : {ids}",
  "reload.success": "Langues rechargées : {count}"
}
```

Run `/pie reload` in game or `pie reload` in the console after adding, editing or deleting
files. The command scans the directory without restarting the server, recompiling the plugin
or resetting expansions and caches. It never writes files. Pumpkin registers command and
permission descriptions once at startup using the English pack.

- For each key, a client using `fr-CA` tries `fr_ca.json`, `fr.json`, `en_us.json`, then
  bundled English. Locale names ignore case and treat hyphens and underscores alike.
- Use a flat JSON object with string values. Keep the template's named arguments, such as
  `{id}`, `{description}` and `{ids}`. Translation keys are case-insensitive.
- If a reload fails, the previous translations stay active. The log identifies invalid JSON,
  duplicate keys or conflicting filenames. Fix the files and run the command again.
  The limits are 256 files, 256 KiB per file and 8 MiB in total. Each translation can use up
  to 32 KiB of UTF-8 text. If replacing arguments would exceed this limit, the message ends
  with an ellipsis.

## License

GPL-3.0-only, matching the Pumpkin server. See [LICENSE](LICENSE).

One consequence worth knowing: this crate is meant to be depended on, and GPL-3.0 carries over to
anything that copies it. Talking to the provider over IPC does not, because no code is shared, so a
permissively licensed plugin can speak the protocol without touching this repository.
