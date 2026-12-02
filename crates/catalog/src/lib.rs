//! Consumer-only catalog of all supported titles in the workspace (#407).
//!
//! Each title crate is the single source of truth for its own [`Title`]
//! declaration (identity, display name, image, audio bank, declared machine,
//! and playability guide). `core` stays strictly title-agnostic (Golden Rule 4),
//! while consumer crates such as `lego-legacy-launcher` read [`TITLES`] here.

pub use hotwheels_stunt_track_driver::HOT_WHEELS_STUNT_TRACK_DRIVER;
pub use lego_alpha_team::LEGO_ALPHA_TEAM;
pub use lego_chess::{GM16, LEGO_CHESS};
pub use lego_island::LEGO_ISLAND;
pub use lego_island_2::LEGO_ISLAND_2;
use lego_legacy_core::Title;
pub use lego_racers::LEGO_RACERS;
pub use lego_rock_raiders::ROCK_RAIDERS;
pub use lego_stunt_rally::LEGO_STUNT_RALLY;
pub use legoland::LEGOLAND;

/// Every supported title in the workspace, in the order they joined:
/// LEGO Rock Raiders, Hot Wheels Stunt Track Driver, LEGO Alpha Team,
/// LEGO Island, LEGO Chess, LEGO Racers, LEGOLAND, LEGO Island 2, and
/// LEGO Stunt Rally.
pub const TITLES: &[&Title] = &[
    &ROCK_RAIDERS,
    &HOT_WHEELS_STUNT_TRACK_DRIVER,
    &LEGO_ALPHA_TEAM,
    &LEGO_ISLAND,
    &LEGO_CHESS,
    &LEGO_RACERS,
    &LEGOLAND,
    &LEGO_ISLAND_2,
    &LEGO_STUNT_RALLY,
];

/// One committed `.route` script embedded at compile time for consumers such as
/// `lego-tv` (#461).
///
/// Kept in `crates/catalog` (never `core` or title binaries) so title binaries
/// stay lean and only catalog consumers link bundled routes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BundledRoute {
    /// Catalog title key (`Title::key`, e.g. `"lego-racers"`).
    pub title: &'static str,
    /// Route stem without the `.route` suffix (e.g. `"first-race"`).
    pub name: &'static str,
    /// Full `#lego-legacy-route 1` script text.
    pub text: &'static str,
}

/// Every committed `titles/*/routes/*.route` script in the workspace (#461).
pub const BUNDLED_ROUTES: &[BundledRoute] = &[
    BundledRoute {
        title: "hotwheels-stunt-track-driver",
        name: "first-race",
        text: include_str!("../../../titles/hotwheels-stunt-track-driver/routes/first-race.route"),
    },
    BundledRoute {
        title: "hotwheels-stunt-track-driver",
        name: "secret-track",
        text: include_str!(
            "../../../titles/hotwheels-stunt-track-driver/routes/secret-track.route"
        ),
    },
    BundledRoute {
        title: "hotwheels-stunt-track-driver",
        name: "wire-gold-medal",
        text: include_str!(
            "../../../titles/hotwheels-stunt-track-driver/routes/wire-gold-medal.route"
        ),
    },
    BundledRoute {
        title: "lego-alpha-team",
        name: "adventure-mission-1",
        text: include_str!("../../../titles/lego-alpha-team/routes/adventure-mission-1.route"),
    },
    BundledRoute {
        title: "lego-alpha-team",
        name: "first-mission",
        text: include_str!("../../../titles/lego-alpha-team/routes/first-mission.route"),
    },
    BundledRoute {
        title: "lego-alpha-team",
        name: "menu",
        text: include_str!("../../../titles/lego-alpha-team/routes/menu.route"),
    },
    BundledRoute {
        title: "lego-alpha-team",
        name: "select-adventure",
        text: include_str!("../../../titles/lego-alpha-team/routes/select-adventure.route"),
    },
    BundledRoute {
        title: "lego-chess",
        name: "checkmate",
        text: include_str!("../../../titles/lego-chess/routes/checkmate.route"),
    },
    BundledRoute {
        title: "lego-chess",
        name: "first-light",
        text: include_str!("../../../titles/lego-chess/routes/first-light.route"),
    },
    BundledRoute {
        title: "lego-chess",
        name: "intro",
        text: include_str!("../../../titles/lego-chess/routes/intro.route"),
    },
    BundledRoute {
        title: "lego-chess",
        name: "load-game",
        text: include_str!("../../../titles/lego-chess/routes/load-game.route"),
    },
    BundledRoute {
        title: "lego-chess",
        name: "pirates-vs-ai-checkmate",
        text: include_str!("../../../titles/lego-chess/routes/pirates-vs-ai-checkmate.route"),
    },
    BundledRoute {
        title: "lego-chess",
        name: "save-game",
        text: include_str!("../../../titles/lego-chess/routes/save-game.route"),
    },
    BundledRoute {
        title: "lego-chess",
        name: "skip-krisalis",
        text: include_str!("../../../titles/lego-chess/routes/skip-krisalis.route"),
    },
    BundledRoute {
        title: "lego-chess",
        name: "throne-room",
        text: include_str!("../../../titles/lego-chess/routes/throne-room.route"),
    },
    BundledRoute {
        title: "lego-island",
        name: "first-light",
        text: include_str!("../../../titles/lego-island/routes/first-light.route"),
    },
    BundledRoute {
        title: "lego-island",
        name: "first-ride",
        text: include_str!("../../../titles/lego-island/routes/first-ride.route"),
    },
    BundledRoute {
        title: "lego-island",
        name: "first-save",
        text: include_str!("../../../titles/lego-island/routes/first-save.route"),
    },
    BundledRoute {
        title: "lego-island",
        name: "information-center",
        text: include_str!("../../../titles/lego-island/routes/information-center.route"),
    },
    BundledRoute {
        title: "lego-island",
        name: "maintainer-first-play",
        text: include_str!("../../../titles/lego-island/routes/maintainer-first-play.route"),
    },
    BundledRoute {
        title: "lego-island",
        name: "pizza-delivery",
        text: include_str!("../../../titles/lego-island/routes/pizza-delivery.route"),
    },
    BundledRoute {
        title: "lego-island",
        name: "race-track-complete",
        text: include_str!("../../../titles/lego-island/routes/race-track-complete.route"),
    },
    BundledRoute {
        title: "lego-island-2",
        name: "first-light",
        text: include_str!("../../../titles/lego-island-2/routes/first-light.route"),
    },
    BundledRoute {
        title: "lego-island-2",
        name: "lego-island-hub",
        text: include_str!("../../../titles/lego-island-2/routes/lego-island-hub.route"),
    },
    BundledRoute {
        title: "lego-island-2",
        name: "reload-save",
        text: include_str!("../../../titles/lego-island-2/routes/reload-save.route"),
    },
    BundledRoute {
        title: "lego-racers",
        name: "build-racer",
        text: include_str!("../../../titles/lego-racers/routes/build-racer.route"),
    },
    BundledRoute {
        title: "lego-racers",
        name: "first-light",
        text: include_str!("../../../titles/lego-racers/routes/first-light.route"),
    },
    BundledRoute {
        title: "lego-racers",
        name: "first-race",
        text: include_str!("../../../titles/lego-racers/routes/first-race.route"),
    },
    BundledRoute {
        title: "lego-rock-raiders",
        name: "first-light",
        text: include_str!("../../../titles/lego-rock-raiders/routes/first-light.route"),
    },
    BundledRoute {
        title: "lego-rock-raiders",
        name: "first-mission",
        text: include_str!("../../../titles/lego-rock-raiders/routes/first-mission.route"),
    },
    BundledRoute {
        title: "lego-rock-raiders",
        name: "level-select",
        text: include_str!("../../../titles/lego-rock-raiders/routes/level-select.route"),
    },
    BundledRoute {
        title: "lego-rock-raiders",
        name: "mission-1-complete",
        text: include_str!("../../../titles/lego-rock-raiders/routes/mission-1-complete.route"),
    },
    BundledRoute {
        title: "lego-stunt-rally",
        name: "championship-race-1",
        text: include_str!("../../../titles/lego-stunt-rally/routes/championship-race-1.route"),
    },
    BundledRoute {
        title: "lego-stunt-rally",
        name: "construction-mode",
        text: include_str!("../../../titles/lego-stunt-rally/routes/construction-mode.route"),
    },
    BundledRoute {
        title: "lego-stunt-rally",
        name: "first-light",
        text: include_str!("../../../titles/lego-stunt-rally/routes/first-light.route"),
    },
    BundledRoute {
        title: "lego-stunt-rally",
        name: "reload-save",
        text: include_str!("../../../titles/lego-stunt-rally/routes/reload-save.route"),
    },
    BundledRoute {
        title: "legoland",
        name: "first-light",
        text: include_str!("../../../titles/legoland/routes/first-light.route"),
    },
    BundledRoute {
        title: "legoland",
        name: "level-1",
        text: include_str!("../../../titles/legoland/routes/level-1.route"),
    },
    BundledRoute {
        title: "legoland",
        name: "tutorial-1",
        text: include_str!("../../../titles/legoland/routes/tutorial-1.route"),
    },
];
