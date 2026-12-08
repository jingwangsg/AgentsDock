pub mod engine;
pub mod features;
pub mod ffi;
pub mod fleet;
pub mod markdown;
pub mod storage;
pub mod sync;
pub mod terminal;
pub mod timeline;

pub use engine::{AgentsDockEngine, EngineCommand, EngineCommandResult, EngineSnapshot};
pub use features::{
    export_session_html, export_session_jsonl, export_session_markdown, parse_and_next_cron,
    sort_sessions, ProfileScopeFence, SecurePeerIdentity, WorkspaceGitEngine,
};
pub use fleet::{FleetAggregator, FleetSessionDelta, FleetStats};
pub use markdown::{IncrementalMarkdownCache, RenderBlock, RenderInline};
pub use storage::{CacheMergeError, EventPageFilter, LocalStore, OutboxItem, SearchHit};
pub use sync::{BandwidthController, DualTransportClient};
pub use terminal::VirtualTerminal;
pub use timeline::{
    project_semantic_timeline, NotificationDedupLedger, SemanticRun, SemanticTimeline,
    SubagentProjection, TimelineRow,
};
