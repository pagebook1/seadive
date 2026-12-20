mod executor;
mod keys;
pub mod live;
pub mod permissions;
mod screen;
pub mod stopkey;

/// Magic tag written to `EventField::EVENT_SOURCE_USER_DATA` on every synthetic event
/// posted by [`MacExecutor`], so [`stopkey::watch`] ignores Updraft's own input.
pub(crate) const UPDRAFT_EVENT_TAG: i64 = 0x5550_4452_4146_5401;

pub use executor::{chrome_is_default, focus_existing_chrome, launch_app, launch_url, launch_link, launch_link_in, navigate_chrome, navigate_chrome_tracked, navigate_chrome_continuation, forget_chrome_tab, prepare_launches, MacExecutor};
pub use keys::{parse_key_combo, KeyCombo};
pub use live::{LiveScreen, LiveSensors};
pub use screen::{downscale_dimensions, map_px_to_pt, DisplayBounds, MacScreen, MAX_LONG_EDGE};
pub use stopkey::{MouseArm, StopKeyGuard, StopReason, StopTriggers};

mod workbench;
pub use workbench::{focus_workbench, WorkbenchTab};
