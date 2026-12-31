//! The placeholders the provider answers itself.
//!
//! A placeholder earns a place here only when it is vanilla state a third party
//! has no better source for. Everything else is meant to arrive as an
//! expansion.
//!
//! Resource getters are scoped to one resolution.

use pumpkin_plugin_api::{Player, Server};

/// What a resolver is allowed to look at.
pub struct ResolveContext<'a> {
    /// The server, for the `server_` namespace.
    pub server: &'a Server,
    /// The player the text is being rendered for, if any.
    pub viewer: Option<&'a Player>,
    /// The token's argument, if it carried one.
    pub argument: Option<&'a str>,
}

/// A built in placeholder.
pub struct Builtin {
    /// The identifier between the percent signs.
    pub id: &'static str,
    /// One line about what it is, shown by `/pie`.
    pub description: &'static str,
    /// Computes the value, or [`None`] to leave the placeholder alone.
    resolve: Option<fn(&ResolveContext<'_>) -> Option<String>>,
    /// Whether the placeholder takes an argument.
    pub takes_arg: bool,
}

impl Builtin {
    pub async fn resolve(&self, context: &ResolveContext<'_>) -> Option<String> {
        match self.resolve {
            Some(resolve) => resolve(context),
            None => Some(
                context
                    .viewer?
                    .has_permission(context.argument?.to_owned())
                    .await
                    .to_string(),
            ),
        }
    }
}

/// Trims a float for display, so `20.00` reads as `20` and `-0.00` as `0`.
fn number(value: f64, places: u32) -> String {
    let text = format!("{:.*}", places as usize, value);
    let trimmed = text.trim_end_matches('0').trim_end_matches('.');
    if trimmed.is_empty() || trimmed == "-" {
        "0".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Every built in placeholder, in the order `/pie` lists them.
pub static BUILTINS: &[Builtin] = &[
    Builtin {
        id: "player_name",
        description: "The viewer's name",
        resolve: Some(|context| Some(context.viewer?.get_name())),
        takes_arg: false,
    },
    Builtin {
        id: "player_uuid",
        description: "The viewer's unique id",
        resolve: Some(|context| Some(context.viewer?.get_id().to_string())),
        takes_arg: false,
    },
    Builtin {
        id: "player_ip",
        description: "The viewer's IP address",
        resolve: Some(|context| Some(context.viewer?.get_ip())),
        takes_arg: false,
    },
    Builtin {
        id: "player_gamemode",
        description: "The viewer's game mode",
        resolve: Some(|context| {
            // The WIT enum has no `Display`, so its `Debug` name is the case.
            Some(format!("{:?}", context.viewer?.get_gamemode()).to_lowercase())
        }),
        takes_arg: false,
    },
    Builtin {
        id: "player_team",
        description: "The viewer's scoreboard team",
        resolve: Some(|context| Some(context.viewer?.get_team()?.to_string())),
        takes_arg: false,
    },
    Builtin {
        id: "player_ping",
        description: "The viewer's latency in milliseconds",
        resolve: Some(|context| Some(context.viewer?.get_ping().to_string())),
        takes_arg: false,
    },
    Builtin {
        id: "player_health",
        description: "The viewer's health",
        resolve: Some(|context| Some(number(f64::from(context.viewer?.get_health()), 1))),
        takes_arg: false,
    },
    Builtin {
        id: "player_max_health",
        description: "The viewer's maximum health",
        resolve: Some(|context| Some(number(f64::from(context.viewer?.get_max_health()), 1))),
        takes_arg: false,
    },
    Builtin {
        id: "player_has_permission",
        description: "Whether the viewer holds a permission node",
        resolve: None,
        takes_arg: true,
    },
    Builtin {
        id: "server_online",
        description: "Players currently online",
        resolve: Some(|context| Some(context.server.get_player_count().to_string())),
        takes_arg: false,
    },
    Builtin {
        id: "server_max_players",
        description: "Player slots on the server",
        resolve: Some(|context| Some(context.server.get_max_players().to_string())),
        takes_arg: false,
    },
    Builtin {
        id: "server_tps",
        description: "Server ticks per second",
        resolve: Some(|context| Some(number(context.server.get_tps(), 2))),
        takes_arg: false,
    },
    Builtin {
        id: "server_mspt",
        description: "Mean milliseconds per tick",
        resolve: Some(|context| Some(number(context.server.get_mspt(), 2))),
        takes_arg: false,
    },
    Builtin {
        id: "player_world",
        description: "Viewer world name",
        resolve: Some(|context| Some(context.viewer?.get_world().get_name())),
        takes_arg: false,
    },
    Builtin {
        id: "player_dimension",
        description: "Viewer dimension identifier",
        resolve: Some(|context| Some(context.viewer?.get_world().get_dimension())),
        takes_arg: false,
    },
    Builtin {
        id: "player_x",
        description: "Viewer X coordinate",
        resolve: Some(|context| Some(number(context.viewer?.get_position().0, 2))),
        takes_arg: false,
    },
    Builtin {
        id: "player_y",
        description: "Viewer Y coordinate",
        resolve: Some(|context| Some(number(context.viewer?.get_position().1, 2))),
        takes_arg: false,
    },
    Builtin {
        id: "player_z",
        description: "Viewer Z coordinate",
        resolve: Some(|context| Some(number(context.viewer?.get_position().2, 2))),
        takes_arg: false,
    },
    Builtin {
        id: "player_biome",
        description: "Viewer biome",
        resolve: Some(|context| {
            Some({
                let player = context.viewer?;
                let (x, y, z) = player.get_position();
                let biome =
                    player
                        .get_world()
                        .get_biome(pumpkin_plugin_api::host::common::BlockPos {
                            x: x.floor() as i32,
                            y: y.floor() as i32,
                            z: z.floor() as i32,
                        });
                let name = format!("{biome:?}");
                let mut result = String::from("minecraft:");
                for (i, c) in name.chars().enumerate() {
                    if i > 0 && c.is_ascii_uppercase() {
                        result.push('_');
                    }
                    result.push(c.to_ascii_lowercase());
                }
                result
            })
        }),
        takes_arg: false,
    },
    Builtin {
        id: "player_client_edition",
        description: "Viewer client edition",
        resolve: Some(|context| {
            Some(if context.viewer?.as_java().is_some() {
                "java".to_owned()
            } else if context.viewer?.as_bedrock().is_some() {
                "bedrock".to_owned()
            } else {
                return None;
            })
        }),
        takes_arg: false,
    },
    Builtin {
        id: "player_food_level",
        description: "Viewer hunger level",
        resolve: Some(|context| Some(context.viewer?.get_food_level().to_string())),
        takes_arg: false,
    },
    Builtin {
        id: "player_saturation",
        description: "Viewer food saturation",
        resolve: Some(|context| Some(number(f64::from(context.viewer?.get_saturation()), 2))),
        takes_arg: false,
    },
    Builtin {
        id: "player_xp_level",
        description: "Viewer experience level",
        resolve: Some(|context| Some(context.viewer?.get_experience_level().to_string())),
        takes_arg: false,
    },
    Builtin {
        id: "player_xp_points",
        description: "Viewer total experience points",
        resolve: Some(|context| Some(context.viewer?.get_experience_points().to_string())),
        takes_arg: false,
    },
    Builtin {
        id: "player_xp_progress",
        description: "Viewer experience progress (0 to 1)",
        resolve: Some(|context| {
            Some(number(
                f64::from(context.viewer?.get_experience_progress()),
                3,
            ))
        }),
        takes_arg: false,
    },
    Builtin {
        id: "player_deaths",
        description: "Viewer deaths",
        resolve: Some(|context| {
            Some(
                context
                    .viewer?
                    .get_custom_statistic(pumpkin_plugin_api::CustomStatistic::Deaths)
                    .to_string(),
            )
        }),
        takes_arg: false,
    },
    Builtin {
        id: "player_mob_kills",
        description: "Viewer mob kills",
        resolve: Some(|context| {
            Some(
                context
                    .viewer?
                    .get_custom_statistic(pumpkin_plugin_api::CustomStatistic::MobKills)
                    .to_string(),
            )
        }),
        takes_arg: false,
    },
    Builtin {
        id: "player_kills",
        description: "Viewer kills",
        resolve: Some(|context| {
            Some(
                context
                    .viewer?
                    .get_custom_statistic(pumpkin_plugin_api::CustomStatistic::PlayerKills)
                    .to_string(),
            )
        }),
        takes_arg: false,
    },
    Builtin {
        id: "player_playtime",
        description: "Viewer play time in ticks",
        resolve: Some(|context| {
            Some(
                context
                    .viewer?
                    .get_custom_statistic(pumpkin_plugin_api::CustomStatistic::PlayTime)
                    .to_string(),
            )
        }),
        takes_arg: false,
    },
    Builtin {
        id: "player_advancement_done",
        description: "Whether the specified advancement is complete",
        resolve: Some(|context| {
            Some(
                context
                    .viewer?
                    .get_advancement_progress(context.argument?)?
                    .done
                    .to_string(),
            )
        }),
        takes_arg: true,
    },
];

/// Looks a built in up by id, ignoring case.
#[must_use]
pub fn find(id: &str) -> Option<&'static Builtin> {
    let bytes = id.as_bytes();
    if bytes.len() < 8 || bytes[6] != b'_' {
        return None;
    }
    let prefix = &id[..7];
    if !prefix.eq_ignore_ascii_case("player_") && !prefix.eq_ignore_ascii_case("server_") {
        return None;
    }
    BUILTINS
        .iter()
        .find(|builtin| builtin.id.eq_ignore_ascii_case(id))
}

/// How many built ins there are, for `/pie` and `ping`.
#[must_use]
pub const fn count() -> usize {
    BUILTINS.len()
}
