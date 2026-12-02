//! Composable control plane unifying human play, live agent control, piped
//! TAS/route tasks, and HTTP/UDS introspection over any [`crate::host::Host`]
//! (#308, #309).
//!
//! Strictly outside guest state (Golden Rules 1 & 2, ADR-0001): every action
//! compiles into deterministic [`crate::host::Input`] events delivered at flip
//! boundaries or between-flip input polls, automatically recorded into
//! `#lego-legacy-route 1`.

pub mod bus;
pub mod cursor;
pub mod host;
pub mod http;
pub mod inspect;
pub mod json;
pub mod meta;
pub mod observe;
pub mod snapshot;
pub mod spectator;
pub mod stdio;
pub mod timeline;
#[cfg(unix)]
pub mod unix;
pub mod ws;

pub use bus::{
    ActionFeedEntry, AgentState, AgentStatePatch, AudioBlock, AudioWait, Command, ControlBus,
    ControlConfig, ControlStatus, ExecMode, FrameDiff, FrameInfoData, FrameSnapshot, InputOwner,
    Response, ResponseData, RewindResult, WaitResult, AUDIO_RING_CAPACITY,
};
pub use cursor::CursorModel;
pub use host::{service_flip_boundary, ControlHost};
pub use http::{
    write_session_registry, ExtraRoutes, HttpContext, HttpRequest, HttpResponse, HttpServer,
    SessionRegistryGuard, StreamIo,
};
pub use meta::{format_controls_json, format_goals_json, format_meta_json, write_title_guide};
pub use snapshot::{SnapshotOp, SnapshotReply, SnapshotSummary};
pub use spectator::SpectatorRoutes;
pub use stdio::StdioBridge;
pub use timeline::{Action, ActionError, ScheduleReport, Timeline};
#[cfg(unix)]
pub use unix::UnixServer;
