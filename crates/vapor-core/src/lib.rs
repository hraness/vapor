#[allow(clippy::large_enum_variant)]
pub mod contracts;
pub mod dispatch;
pub mod lease;
pub mod naming;
pub mod ranking;
pub mod rotation;
pub mod routing_config;

pub use contracts::*;
pub use dispatch::{
    DEFAULT_MAX_PANES_PER_WINDOW, ResolvedDispatch, RexBlockInfo, RexBlockSlot, RexSessionInfo,
    RexWindowInfo, RouteIntent, RoutePlacement, RoutePlan, SplitDirection, apply_route_override,
    classify_window_bucket, classify_window_bucket_with_config, extract_at_project, make_pane_slug,
    resolve_dispatch_with_config, route_dispatch, route_dispatch_with_config,
};
pub use lease::{PoolLedger, RemoveAccountError};
pub use naming::{
    NameSignals, builtin_session_name, clean_terminal_title, strip_status_glyph, tidy_title,
};
pub use ranking::{
    LimitContext, QuotaBucket, RankKey, decide_on_limit, is_five_hour_demoted, rank_accounts,
    rank_key,
};
pub use rotation::InPlaceRotation;
pub use routing_config::{RouteOverride, RoutingConfig, RoutingRule};
