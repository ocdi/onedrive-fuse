#[macro_use]
pub mod logging;
pub mod activity;
pub mod auth_status;
mod badges;
pub mod cache;
pub mod conflict_protocol;
mod connectivity;
pub mod credentials;
mod delete_status;
pub mod deletes;
mod delta;
mod desktop;
pub use desktop::sync_now;
pub mod directory_rules;
pub mod drive;
mod folders;
pub mod fs;
pub mod graph;
pub mod local_only;
mod metadata;
pub mod moves;
pub mod offline;
mod online;
mod scope;
pub mod setup_protocol;
mod shared_edits;
pub mod sharing;
pub mod shutdown;
mod writeback;

/// Monotonic elapsed time including Linux system suspend.
fn boottime() -> std::time::Duration {
    rustix::time::clock_gettime(rustix::time::ClockId::Boottime)
        .try_into()
        .expect("nonnegative boot time")
}

fn utc_millis(value: std::time::SystemTime) -> String {
    time::OffsetDateTime::from(value)
        .format(time::macros::format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
        ))
        .expect("fixed UTC timestamp format")
}
