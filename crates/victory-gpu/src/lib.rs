//! D3D12.X on host D3D12.
//!
//! D3D12.X records commands from code inlined into the title, which writes
//! packets into the command list while its put pointer is below a limit and
//! calls the list's method otherwise. Our lists keep the limits at zero, so
//! every command arrives here as a call, to be run on host D3D12. The
//! title's GPU addresses are CPU addresses (console memory is unified).
//!
//! [`device`] is the device object titles create, [`dxgi`] its adapter side,
//! [`resource`] heaps and resources, [`fence`] fences, [`queue`] command
//! queues, [`list`] command allocators and lists, [`descriptor`]
//! descriptor heaps, [`root`] root signatures, [`query`] query heaps,
//! [`signature`] command signatures, [`pipeline`] pipeline states,
//! [`frame`] frame pacing, [`object`] what all console graphics objects
//! share, [`console`] which console model the title sees. Planned:
//! `present` (swap chain).

/// The same checked-in build number used by the command-line front end.
pub const BUILD_VERSION: &str = concat!("0.", env!("VICTORY_BUILD_NUMBER"));

#[cfg(windows)]
mod ambient;
#[cfg(all(windows, feature = "diagnostics"))]
mod capture;
#[cfg(windows)]
mod compose;
pub mod console;
pub mod stream_budget;
#[cfg(all(windows, feature = "diagnostics"))]
mod copystat;
#[cfg(all(windows, feature = "diagnostics"))]
mod faultbook;
#[cfg(windows)]
mod cores;
pub mod descriptor;
pub mod device;
#[cfg(windows)]
mod draw;
pub mod dxgi;
pub mod fence;
pub mod frame;
#[cfg(all(windows, feature = "diagnostics"))]
mod book;
#[cfg(windows)]
mod host;
#[cfg(windows)]
mod indirect;
#[cfg(windows)]
mod inplace;
#[cfg(windows)]
mod nrmb_home;
#[cfg(windows)]
mod nrmb_shared;
#[cfg(windows)]
pub(crate) mod nrmb_residency;
#[cfg(windows)]
pub use inplace::nrmb_stream_window;
#[cfg(windows)]
mod nrmb_ram;
#[cfg(windows)]
mod nrmb_rage;
#[cfg(windows)]
mod nrmb_native;
#[cfg(windows)]
pub mod nrmb_source;
#[cfg(windows)]
pub mod nrmb_water;
#[cfg(windows)]
pub mod nrmb_owned;
#[cfg(windows)]
pub mod nrmb_cpu;
#[cfg(windows)]
mod nrmb_display_arena;
#[cfg(windows)]
pub mod nrmb_contract_trace;
#[cfg(windows)]
pub mod nrmb_stream_pool;
#[cfg(windows)]
pub mod nrmb_texture;
#[cfg(windows)]
pub use nrmb_display_arena::{arm as nrmb_display_arm,reserve_terminal as nrmb_display_reserve_terminal,free_terminal as nrmb_display_free_terminal};
#[cfg(windows)]
pub use nrmb_rage::{allocated as nrmb_rage_allocated, freeing as nrmb_rage_freeing};
#[cfg(windows)]
pub use nrmb_ram::{available as nrmb_ram_available, register as nrmb_ram_register, register_stream as nrmb_ram_register_stream,
    register_transient as nrmb_ram_register_transient,
    handle as nrmb_ram_handle, destroy as nrmb_ram_destroy,
    tracking as nrmb_ram_tracking, target_ranges as nrmb_ram_target_ranges,
    target_page as nrmb_ram_target_page, source_event as nrmb_ram_source_event};
#[cfg(windows)]
pub(crate) mod nrmb_mapping;
#[cfg(windows)]
pub(crate) mod nrmb_journal;
#[cfg(windows)]
pub(crate) mod nrmb_tiles;
#[cfg(windows)]
pub(crate) mod nrmb_placement;
// Compatibility imports only: there is no separate VUM implementation.
#[cfg(windows)]
mod vum {
    pub(crate) use crate::nrmb_mapping::*;
    pub(crate) use crate::nrmb_residency as demand;
    pub(crate) use crate::nrmb_journal as homes;
    pub(crate) use crate::nrmb_tiles as virtual_address;
    pub(crate) use crate::nrmb_placement as placement;
}
#[cfg(windows)]
pub use crate::nrmb_mapping::{allocate as vum_allocate, release as vum_release, generic_physical_experiment as vum_physical_experiment,
    physical_budget as vum_physical_budget, register_pool as vum_register_pool};
#[cfg(windows)]
pub use crate::nrmb_mapping::{nrmb_register_ring_section, nrmb_ring_layout, nrmb_ring_event};
#[cfg(windows)]
pub use nrmb_home::{register_transient_bank as nrmb_register_transient_bank,note_transient_mapping as nrmb_note_transient_mapping};
#[cfg(windows)]
pub use crate::nrmb_residency::{allocate as vum_demand_allocate, release as vum_demand_release,
    physical_access as vum_physical_access, physical_access_origin as vum_physical_access_origin, before_physical_map as vum_before_physical_map, CpuAccess as VumCpuAccess};
#[cfg(windows)]
mod land;
pub mod list;
pub mod object;
pub mod pipeline;
#[cfg(windows)]
mod picked;
#[cfg(windows)]
mod pool;
#[cfg(all(windows, feature = "diagnostics"))]
mod popwatch;
#[cfg(windows)]
mod primitive;
pub mod query;
pub mod queue;
#[cfg(all(windows, feature = "diagnostics"))]
pub mod replay;
#[cfg(windows)]
mod residency;
#[cfg(windows)]
pub mod memory_audit;
pub mod resource;
pub mod root;
#[cfg(windows)]
mod safecopy;
#[cfg(windows)]
mod sampler;
#[cfg(windows)]
pub mod shader_cache;
#[cfg(windows)]
mod memory;
#[cfg(windows)]
mod shadow;
#[cfg(windows)]
mod tiles;
pub mod signature;
mod switch;
#[cfg(all(windows, feature = "diagnostics"))]
mod ab;
#[cfg(windows)]
mod tdr;
#[cfg(windows)]
mod texture;
pub mod timeline;
#[cfg(windows)]
pub mod titlewrite;
#[cfg(windows)]
mod upload;
#[cfg(windows)]
mod watch;
#[cfg(windows)]
mod texback;

#[cfg(windows)]
pub use host::{on_failure,on_window_close};

/// The runtime graphics overlay owns host input while open.
#[cfg(windows)]
pub fn settings_menu_open() -> bool {
    host::settings_menu::is_open()
}

/// Whether `switch` is on now, if it is one of those `VICTORY_AB` turns on and
/// off while the title runs (`ab`).
#[cfg(all(windows, feature = "diagnostics"))]
pub fn switched(switch: &str) -> Option<bool> {
    ab::pick(switch)
}

/// What the frame is at (`copystat::phase`), for the sampling profiler.
#[cfg(all(windows, feature = "diagnostics"))]
pub fn frame_phase() -> u32 {
    copystat::phase()
}
#[cfg(windows)]
pub use inplace::{title_memory_freeing, title_memory_section, title_memory_section_gone, title_memory_view};
#[cfg(windows)]
pub use watch::{
    kernel_writing, title_memory_allocated, title_memory_native_committed, title_memory_freed, title_memory_reading, title_memory_remapped,
    title_memory_remapping, title_memory_splitting, title_memory_unmapping, title_memory_written,
    writing as kernel_will_write,
};
