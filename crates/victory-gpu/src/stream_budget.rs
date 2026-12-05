//! Source-level RAGE streaming demand policy. Independent of physical owners.
//! Choose capacity before the pager creates page IDs; never resize live pools.
use std::sync::atomic::{AtomicU64, Ordering::{Acquire, Release, Relaxed}};

pub const MIB: u64 = 1 << 20;
pub const SERIES_S_BYTES: u64 = 3977 * MIB;
pub const SERIES_X_BYTES: u64 = 6236 * MIB;
const ALIGN: u64 = 16 * MIB;
const PAGE: u64 = 64 << 10;
const MIN: u64 = 1536 * MIB;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request { Stock, Auto, Limit(u64) }
impl Request {
    pub fn parse(spec: &str) -> Option<Self> {
        let s = spec.trim();
        if s.eq_ignore_ascii_case("auto") || s.is_empty() { return Some(Self::Auto); }
        if s == "0" || s.eq_ignore_ascii_case("stock") || s.eq_ignore_ascii_case("off") {
            return Some(Self::Stock);
        }
        let mib = s.parse::<u64>().ok()?;
        (1536..=6236).contains(&mib).then(|| Self::Limit(mib * MIB))
    }
}
#[derive(Clone, Copy, Debug, Default)]
pub struct Memory {
    pub available_ram: u64,
    pub available_commit: u64,
    pub local_budget: u64,
    pub local_used: u64,
}
#[cfg(windows)]
pub fn sample() -> Option<Memory> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    if unsafe { GlobalMemoryStatusEx(&mut m) } == 0 { return None; }
    // Query the actual selected adapter; do not instantiate a second device.
    let [local_budget, local_used, _, _] = crate::host::made_host()?.video_memory()?;
    if local_budget == 0 || m.ullTotalPhys == 0 { return None; }
    Some(Memory { available_ram: m.ullAvailPhys, available_commit: m.ullAvailPageFile,
        local_budget, local_used })
}

/// RAM, commit and VRAM are separate constraints, not additive pools.
/// Reserve room for post-init work. The floor is a policy choice, not
/// an assertion that the title can always run under severe pressure.
pub fn choose(stock: u64, request: Request, memory: Option<Memory>) -> u64 {
    if !matches!(stock, SERIES_S_BYTES | SERIES_X_BYTES) { return stock; }
    let limit = match request {
        Request::Stock => return stock,
        Request::Limit(bytes) => bytes,
        Request::Auto => {
            let Some(m) = memory else { return stock; };
            let ram = m.available_ram.saturating_sub(2048 * MIB);
            let commit = m.available_commit.saturating_sub(2048 * MIB);
            let vram = m.local_budget.saturating_sub(m.local_used).saturating_sub(1536 * MIB);
            ram.min(commit).min(vram)
        }
    };
    if limit >= stock { return stock; }
    (limit.max(MIN) / ALIGN * ALIGN).min(stock)
}

/// Scale from the original category table, with 64 KiB accounting.
/// Preserve zero categories and refuse to turn a positive budget into zero.
pub fn categories(stock: u64, target: u64, source: [u64; 10]) -> Option<[u64; 10]> {
    if stock == 0 || target == 0 || target > stock || target % PAGE != 0
        || source.iter().all(|&b| b == 0) || source.iter().any(|&b| b > stock) {
        return None;
    }
    if stock == target { return Some(source); }
    let mut out = [0; 10];
    for (i, b) in source.into_iter().enumerate() {
        let scaled = (u128::from(b) * u128::from(target) / u128::from(stock)) as u64;
        out[i] = scaled / PAGE * PAGE;
        if b != 0 && out[i] == 0 { return None; }
    }
    Some(out)
}

// Published before the original pager creates any physical IDs.
// Status 0 unobserved, 1 initializing, 2 initialized, 3 failed, 4 refused.
pub(crate) const COLUMNS: [&str; 7] = [
    "rage_stream_original_budget_bytes", "rage_stream_selected_capacity_bytes",
    "rage_stream_initial_ram_available_bytes", "rage_stream_initial_commit_available_bytes",
    "rage_stream_initial_local_budget_bytes", "rage_stream_initial_local_used_bytes",
    "rage_stream_init_status",
];
static STATE: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];
pub fn begin(stock: u64, target: u64, memory: Option<Memory>) {
    let m = memory.unwrap_or_default();
    for (i, b) in [stock, target, m.available_ram, m.available_commit, m.local_budget, m.local_used].into_iter().enumerate() {
        STATE[i].store(b, Release);
    }
    STATE[6].store(1, Release);
}
pub fn finish(success: bool) { STATE[6].store(if success { 2 } else { 3 }, Release); }
pub fn refused() { let _ = STATE[6].compare_exchange(0, 4, Release, Relaxed); }

/// Do not extend existing Series S sparse-owner admission to Series X
/// merely because its selected capacity is smaller.
pub fn series_s_capacity() -> usize {
    if STATE[0].load(Acquire) == SERIES_S_BYTES {
        let selected = STATE[1].load(Acquire);
        if (MIN..=SERIES_S_BYTES).contains(&selected) { return selected as usize; }
    }
    SERIES_S_BYTES as usize
}
pub(crate) fn audit() -> [u64; 7] { STATE.each_ref().map(|n| n.load(Relaxed)) }

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stock_and_manual_only_lower() {
        assert_eq!(choose(SERIES_S_BYTES, Request::Stock, None), SERIES_S_BYTES);
        assert_eq!(choose(SERIES_S_BYTES, Request::Limit(6236 * MIB), None), SERIES_S_BYTES);
        assert_eq!(choose(SERIES_X_BYTES, Request::Limit(3010 * MIB), None), 3008 * MIB);
        assert_eq!(choose(SERIES_S_BYTES, Request::Auto, None), SERIES_S_BYTES);
        assert_eq!(Request::parse("stock"), Some(Request::Stock));
        assert_eq!(Request::parse("3000"), Some(Request::Limit(3000 * MIB)));
        assert_eq!(Request::parse("512"), None);
    }
    #[test]
    fn pressure_is_limited_by_either_domain() {
        let m = Memory { available_ram: 5120 * MIB, available_commit: 20_000 * MIB,
            local_budget: 11_000 * MIB, local_used: 2000 * MIB };
        assert_eq!(choose(SERIES_S_BYTES, Request::Auto, Some(m)), 3072 * MIB);
        let vram = Memory { local_used: 7000 * MIB, ..m };
        assert_eq!(choose(SERIES_S_BYTES, Request::Auto, Some(vram)), 2464 * MIB);
        let low = Memory { available_ram: 100 * MIB, ..m };
        assert_eq!(choose(SERIES_S_BYTES, Request::Auto, Some(low)), MIN);
    }
    #[test]
    fn every_category_scales_without_disabling() {
        let mut original = [512 * MIB; 10];
        original[3] = 0;
        let scaled = categories(SERIES_S_BYTES, 3072 * MIB, original).unwrap();
        assert_eq!(scaled[3], 0);
        for i in 0..10 {
            assert_eq!(scaled[i] % PAGE, 0);
            assert!(scaled[i] <= original[i]);
            assert_eq!(scaled[i], ((u128::from(original[i]) * u128::from(3072 * MIB) /
                u128::from(SERIES_S_BYTES)) as u64 / PAGE) * PAGE);
        }
        assert_eq!(categories(SERIES_S_BYTES, SERIES_S_BYTES, original), Some(original));
        original[3] = PAGE;
        assert!(categories(SERIES_S_BYTES, MIN, original).is_none());
    }
}
