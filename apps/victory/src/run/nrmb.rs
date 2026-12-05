//! RAGE descriptor write notifications for the documented retail image.
//! RVAs and small signatures follow victory-rhi's descriptor map and
//! shadow checks (cyberclanker/victory-rhi at 974deee, GPL-3.0-or-later).

use std::ffi::c_void;
use std::io;
use std::ptr::{copy_nonoverlapping, null, write_bytes};
use std::sync::OnceLock;

use anyhow::{Context, Result, ensure};
use victory_gpu::descriptor::{
    enable_nrmb_descriptor_check, nrmb_descriptor_main_heap, nrmb_descriptors_written,
};
use victory_loader::LoadedImage;
use windows_sys::Win32::System::Diagnostics::Debug::{
    FlushInstructionCache, IMAGE_SCN_MEM_EXECUTE,
};
use windows_sys::Win32::System::Memory::{
    MEM_ADDRESS_REQUIREMENTS, MEM_COMMIT, MEM_EXTENDED_PARAMETER, MEM_RELEASE, MEM_RESERVE,
    MemExtendedParameterAddressRequirements, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE,
    PAGE_READWRITE, VirtualAlloc2, VirtualFree, VirtualProtect,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

#[path = "nrmb_contracts.rs"]
mod contracts;
pub(super) use contracts::{install as install_resource_contracts,finish as finish_resource_contracts,install_streaming};

const RETAIL: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";
const VIEW_BYTES: usize = 32;
const INCREMENT: usize = 0x75E_7000;
const SAMPLER_DELTA: usize = 0x75E_7010;
const MAIN_START: usize = 0x75D_F188;
const MAIN_DESCRIPTORS: usize = 0x75D_F190;
const MAIN_RING_SIZE: usize = 0x75D_F168;
const RING_GPU: usize = 0x75D_F138;
const RING_CPU: usize = 0x75D_F140;
const RING_AUX_A: usize = 0x75D_F148;
const RING_AUX_B: usize = 0x75D_F150;
const RING_POOL_CALL: usize = 0x247_8E22;
const RING_POOL_SIZING: usize = 0x5C5_FF00;

static HOOKS: OnceLock<Hooks> = OnceLock::new();
const SITE_COUNT: usize = 14;

struct Hooks {
    image: usize,
    originals: [usize; SITE_COUNT],
}

fn hooks() -> &'static Hooks {
    HOOKS.get().expect("RHI hooks installed before execution")
}

// All signatures are the Win64 ABI on both sides of the trampoline.
macro_rules! original {
    ($i:literal, ($($arg:ty),*) $(-> $result:ty)?) => {{
        std::mem::transmute::<usize, unsafe extern "system" fn($($arg),*) $(-> $result)?>(hooks().originals[$i])
    }};
}

unsafe fn field<T: Copy>(address: usize) -> T {
    // SAFETY: the wrapper uses addresses and fields the intercepted writer uses.
    unsafe { (address as *const T).read_unaligned() }
}

unsafe fn global<T: Copy>(rva: usize) -> T {
    // SAFETY: the RVA and type are for the identified retail image.
    unsafe { field(hooks().image + rva) }
}

unsafe extern "system" fn flush(handle: usize, kind: u32) {
    // SAFETY: forward the title's parameters to its own function.
    unsafe {
        original!(0, (usize, u32))(handle, kind);
        if kind == 0 {
            nrmb_descriptors_written(handle, VIEW_BYTES);
        } else {
            nrmb_descriptors_written(handle.wrapping_add(global::<usize>(SAMPLER_DELTA)), 16);
        }
    }
}

unsafe extern "system" fn free_slot(handle: usize) {
    // SAFETY: this function's only parameter is its descriptor slot address.
    unsafe { original!(1, (usize))(handle) };
    nrmb_descriptors_written(handle, 4);
}

unsafe fn table_written(table: usize, packed: u32) {
    // SAFETY: the descriptor increment is a u32 global of this image.
    let increment = unsafe { global::<u32>(INCREMENT) };
    let index = (packed >> 16) & 0x3ff;
    nrmb_descriptors_written(
        table.wrapping_add(index.wrapping_mul(increment) as usize),
        VIEW_BYTES,
    );
}

unsafe extern "system" fn table_srv(owner: usize, packed: usize, view: usize) {
    // SAFETY: the original uses these fields, including for its null descriptor.
    unsafe {
        original!(2, (usize, usize, usize))(owner, packed, view);
        table_written(field(owner + 0x10), field(packed));
    }
}

unsafe extern "system" fn table_uav(owner: usize, packed: usize, view: usize) {
    // SAFETY: the UAV copy has the same destination layout as the SRV copy.
    unsafe {
        original!(3, (usize, usize, usize))(owner, packed, view);
        table_written(field(owner + 0x10), field(packed));
    }
}

unsafe extern "system" fn table_raw(table: usize, packed: u32, view: usize) {
    // SAFETY: the raw copy receives the table pointer directly.
    unsafe {
        original!(4, (usize, u32, usize))(table, packed, view);
        table_written(table, packed);
    }
}

unsafe extern "system" fn null_descriptor(object: usize, index: u32, flags: u32) {
    // SAFETY: the null branch reads the view and its output handle before copying.
    unsafe {
        let dest = (field::<u32>(object + 8) == 0)
            .then(|| field::<usize>(field::<usize>(object + 0x28) + 0x18));
        original!(5, (usize, u32, u32))(object, index, flags);
        if let Some(dest) = dest {
            nrmb_descriptors_written(dest, VIEW_BYTES);
        }
    }
}

unsafe extern "system" fn scratch_srv(owner: usize, packed: usize, address: usize) {
    // SAFETY: the scratch copy uses the same packed destination as the table copies.
    unsafe {
        original!(6, (usize, usize, usize))(owner, packed, address);
        table_written(field(owner + 0x10), field(packed));
    }
}

unsafe fn placed_srv_written(list: usize, slot: u32) {
    let slot = usize::from((slot as u16) >> 2);
    // SAFETY: the writer's view record holds its handle at +0x18.
    let handle = unsafe { field(list + 0x1fa20 + slot * 32 + 0x18) };
    nrmb_descriptors_written(handle, VIEW_BYTES);
}

unsafe extern "system" fn placed_srv(
    list: usize,
    slot: u32,
    address: usize,
    size: u64,
    stride: u64,
    format: u8,
) {
    // SAFETY: the title's arguments and layout for a graphics placed SRV.
    unsafe {
        original!(7, (usize, u32, usize, u64, u64, u8))(list, slot, address, size, stride, format);
        placed_srv_written(list, slot);
    }
}

unsafe extern "system" fn placed_srv_compute(
    list: usize,
    slot: u32,
    address: usize,
    size: u64,
    stride: u64,
    format: u8,
) {
    // SAFETY: the compute writer has the same handle layout.
    unsafe {
        original!(8, (usize, u32, usize, u64, u64, u8))(list, slot, address, size, stride, format);
        placed_srv_written(list, slot);
    }
}

unsafe fn raw_cbv_written(list: usize, slot: u32, record_offset: usize) {
    let slot = usize::from((slot as u16) >> 2);
    let record = list + slot * 64 - record_offset;
    // SAFETY: the writer's CBV record holds its handle at +0x38.
    nrmb_descriptors_written(unsafe { field(record + 0x38) }, 16);
}

unsafe extern "system" fn raw_cbv(list: usize, slot: u32, base: u64, offset: u32, size: u64) {
    // SAFETY: graphics CBV writer.
    unsafe {
        original!(9, (usize, u32, u64, u32, u64))(list, slot, base, offset, size);
        raw_cbv_written(list, slot, 0xb340);
    }
}

unsafe extern "system" fn raw_cbv_compute(
    list: usize,
    slot: u32,
    base: u64,
    offset: u32,
    size: u64,
) {
    // SAFETY: compute CBV writer.
    unsafe {
        original!(10, (usize, u32, u64, u32, u64))(list, slot, base, offset, size);
        raw_cbv_written(list, slot, 0xaec0);
    }
}

unsafe fn ring_table_written(desc: usize, dest: usize) {
    // SAFETY: these counts and indices are the table description the writer read.
    unsafe {
        let count = [0xb, 0xd, 0xf]
            .into_iter()
            .map(|off| usize::from(field::<u8>(desc + off)))
            .sum::<usize>();
        for i in 0..count {
            let packed = field::<u32>(desc + 0x18 + i * 4);
            let slot = ((packed >> 16) & 0x3ff) as usize;
            nrmb_descriptors_written(dest + slot * VIEW_BYTES, VIEW_BYTES);
        }
    }
}

unsafe extern "system" fn ring_table(list: usize, desc: usize, dest: usize) {
    // SAFETY: graphics ring-table writer.
    unsafe {
        original!(11, (usize, usize, usize))(list, desc, dest);
        ring_table_written(desc, dest);
    }
}

unsafe extern "system" fn ring_table_compute(list: usize, desc: usize, dest: usize) {
    // SAFETY: compute ring-table writer.
    unsafe {
        original!(12, (usize, usize, usize))(list, desc, dest);
        ring_table_written(desc, dest);
    }
}

unsafe extern "system" fn initialize() -> u64 {
    // SAFETY: the retail initializer returns its result in AL. Preserve RAX.
    unsafe {
        use victory_hle::modules::xmem::{nrmb_ring_begin, nrmb_ring_end};
        // The retail hash and executable hook signatures were checked
        // before startup. Check the documented call itself as well; only
        // an actual direct call to the sizing function is a provenance
        // marker, never a guessed return address.
        let call = hooks().image + RING_POOL_CALL;
        let opcode = field::<u8>(call);
        let disp = field::<i32>(call + 1);
        let returned = call + 5;
        let parent_return = (opcode == 0xe8
            && returned.wrapping_add_signed(disp as isize)
                == hooks().image + RING_POOL_SIZING).then_some(returned);
        nrmb_ring_begin(hooks().image, parent_return);
        let result = original!(13, () -> u64)();
        if result as u8 != 0 {
            let start = global(MAIN_START);
            let bytes = global(MAIN_DESCRIPTORS);
            let ring_bytes = global(MAIN_RING_SIZE);
            nrmb_ring_end(Some([start, bytes, global(RING_CPU), global(RING_GPU),
                ring_bytes, global(RING_AUX_A), global(RING_AUX_B)]));
            nrmb_descriptor_main_heap(start, bytes, ring_bytes);
            nrmb_descriptors_written(start, bytes);
        } else {
            nrmb_ring_end(None);
        }
        result
    }
}

struct Site {
    name: &'static str,
    rva: usize,
    signature: &'static [u8],
    /// Whole instructions displaced by a five-byte branch.
    moved: usize,
    /// Offset of the sole RIP-relative operand in a displaced prefix.
    rip_disp: Option<usize>,
    wrapper: usize,
}

fn sites() -> [Site; SITE_COUNT] {
    let site = |name, rva, signature, moved, wrapper| Site {
        name,
        rva,
        signature,
        moved,
        rip_disp: None,
        wrapper,
    };
    let common_copy: &[u8] = &[
        0x48, 0x83, 0xec, 0x28, 0x4d, 0x85, 0xc0, 0x74, 0x44, 0x8b, 0x02, 0x49, 0x83, 0xc0, 0x18,
        0xba,
    ];
    let placed: &[u8] = &[
        0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x53, 0x48, 0x81, 0xec, 0xa0, 0,
    ];
    let cbv: &[u8] = &[
        0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x38, 0x0f, 0xb7, 0xfa, 0x89, 0xd6, 0x48,
        0x8b,
    ];
    [
        site(
            "descriptor flush",
            0x4ec_c830,
            &[
                0x48, 0x83, 0xec, 0x28, 0x49, 0x89, 0xc9, 0x85, 0xd2, 0x75, 0x22,
            ],
            7,
            flush as *const () as usize,
        ),
        Site {
            rip_disp: Some(6),
            ..site(
                "descriptor free",
                0x4fb_0580,
                &[
                    0x48, 0x89, 0xc8, 0x48, 0x2b, 0x05, 0x5e, 0x6f, 0x63, 2, 0x4c, 0x8b, 0x05,
                ],
                10,
                free_slot as *const () as usize,
            )
        },
        site(
            "SRV table copy",
            0x4fd_2b50,
            common_copy,
            7,
            table_srv as *const () as usize,
        ),
        site(
            "UAV table copy",
            0x4fd_2c60,
            common_copy,
            7,
            table_uav as *const () as usize,
        ),
        site(
            "raw table copy",
            0x4fd_2bf0,
            &[
                0x48, 0x83, 0xec, 0x28, 0x49, 0x8d, 0x40, 0x38, 0x4d, 0x85, 0xc0,
            ],
            8,
            table_raw as *const () as usize,
        ),
        site(
            "null descriptor copy",
            0x555_eb70,
            &[
                0x56, 0x48, 0x83, 0xec, 0x30, 0x89, 0xd0, 0x48, 0x89, 0xca, 0x48, 0x8b, 0x49, 0x28,
            ],
            5,
            null_descriptor as *const () as usize,
        ),
        site(
            "scratch SRV copy",
            0x4e3_1bb0,
            &[
                0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x81, 0xec, 0xa8, 0, 0, 0,
            ],
            5,
            scratch_srv as *const () as usize,
        ),
        site(
            "placed graphics SRV",
            0x4d9_dce0,
            placed,
            6,
            placed_srv as *const () as usize,
        ),
        site(
            "placed compute SRV",
            0x4e3_2500,
            placed,
            6,
            placed_srv_compute as *const () as usize,
        ),
        site(
            "raw graphics CBV",
            0x4da_8e70,
            cbv,
            5,
            raw_cbv as *const () as usize,
        ),
        site(
            "raw compute CBV",
            0x4e6_d0a0,
            cbv,
            5,
            raw_cbv_compute as *const () as usize,
        ),
        site(
            "graphics ring table",
            0x4d9_efc0,
            &[0x48, 0x81, 0xc1, 0x80, 0x27, 0x01, 0, 0xe9, 4, 0, 0, 0],
            7,
            ring_table as *const () as usize,
        ),
        site(
            "compute ring table",
            0x4ee_c8d0,
            &[0x48, 0x81, 0xc1, 0, 0x23, 0x01, 0, 0xe9, 4, 0, 0, 0],
            7,
            ring_table_compute as *const () as usize,
        ),
        site(
            "renderer initializer",
            0x247_8440,
            &[
                0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53,
            ],
            6,
            initialize as *const () as usize,
        ),
    ]
}

const PAGE: usize = 4096;
const STUB_STRIDE: usize = 64;
const RELAY_OFFSET: usize = 32;

struct Stubs(*mut c_void);

impl Stubs {
    fn near(image: usize) -> Result<Self> {
        let mut limits = MEM_ADDRESS_REQUIREMENTS {
            LowestStartingAddress: image.saturating_sub(0x4000_0000).max(0x10000) as *mut c_void,
            HighestEndingAddress: (image + 0x4000_0000 - 1) as *mut c_void,
            Alignment: 0,
        };
        let mut parameter = MEM_EXTENDED_PARAMETER::default();
        parameter.Anonymous1._bitfield = MemExtendedParameterAddressRequirements as u64;
        parameter.Anonymous2.Pointer = (&raw mut limits).cast();
        // SAFETY: fresh reservation in the current process, with one valid parameter.
        let base = unsafe {
            VirtualAlloc2(
                GetCurrentProcess(),
                null(),
                PAGE,
                MEM_RESERVE | MEM_COMMIT,
                PAGE_READWRITE,
                &mut parameter,
                1,
            )
        };
        ensure!(
            !base.is_null(),
            "allocating descriptor trampolines: {}",
            io::Error::last_os_error()
        );
        Ok(Self(base))
    }
}

impl Drop for Stubs {
    fn drop(&mut self) {
        // SAFETY: releases the whole allocation made by Stubs::near.
        unsafe { VirtualFree(self.0, 0, MEM_RELEASE) };
    }
}

fn rel32(next: usize, target: usize) -> Result<[u8; 4]> {
    Ok(i32::try_from(target as i64 - next as i64)
        .context("RHI trampoline out of range")?
        .to_le_bytes())
}

fn indirect_jump(target: usize) -> [u8; 14] {
    // An indirect jump through the following pointer preserves the title's registers.
    let mut jump = [0; 14];
    jump[..2].copy_from_slice(&[0xff, 0x25]);
    jump[6..].copy_from_slice(&(target as u64).to_le_bytes());
    jump
}

struct Patch {
    target: usize,
    moved: usize,
    jump: [u8; 5],
}

/// Prepares all trampolines and verifies the image while its code is untouched.
fn prepare(
    image: &LoadedImage,
    sites: &[Site; SITE_COUNT],
) -> Result<(Stubs, [usize; SITE_COUNT], Vec<Patch>)> {
    let base = image.base();
    let size = image.info().size_of_image as usize;
    for site in sites {
        let end = site.rva + site.signature.len();
        ensure!(
            end <= size
                && image.info().sections.iter().any(|section| {
                    section.characteristics & IMAGE_SCN_MEM_EXECUTE != 0
                        && site.rva >= section.rva as usize
                        && end
                            <= section.rva as usize
                                + section.file_size.min(section.virtual_size) as usize
                }),
            "{} is outside executable code",
            site.name
        );
        // SAFETY: this is a text offset in the identified, mapped image.
        let found = unsafe {
            std::slice::from_raw_parts((base + site.rva) as *const u8, site.signature.len())
        };
        ensure!(
            found == site.signature,
            "{} has a different signature",
            site.name
        );
    }
    let stubs = Stubs::near(base)?;
    let mut originals = [0; SITE_COUNT];
    let mut patches = Vec::with_capacity(sites.len());
    for (i, site) in sites.iter().enumerate() {
        let target = base + site.rva;
        let original = stubs.0 as usize + i * STUB_STRIDE;
        let relay = original + RELAY_OFFSET;
        let mut body = site.signature[..site.moved].to_vec();
        if let Some(offset) = site.rip_disp {
            let disp = i32::from_le_bytes(body[offset..offset + 4].try_into()?);
            let operand = (target + offset + 4).wrapping_add_signed(disp as isize);
            body[offset..offset + 4].copy_from_slice(&rel32(original + offset + 4, operand)?);
        }
        body.extend_from_slice(&indirect_jump(target + site.moved));
        let mut jump = [0xe9; 5];
        jump[1..].copy_from_slice(&rel32(target + 5, relay)?);
        // SAFETY: each trampoline and relay has its own space in the writable allocation.
        unsafe {
            copy_nonoverlapping(body.as_ptr(), original as *mut u8, body.len());
            copy_nonoverlapping(indirect_jump(site.wrapper).as_ptr(), relay as *mut u8, 14);
        }
        originals[i] = original;
        patches.push(Patch {
            target,
            moved: site.moved,
            jump,
        });
    }
    let mut old = 0;
    // SAFETY: applies executable protection to the prepared allocation, then invalidates its code cache.
    unsafe {
        ensure!(
            VirtualProtect(stubs.0, PAGE, PAGE_EXECUTE_READ, &mut old) != 0,
            "sealing descriptor trampolines: {}",
            io::Error::last_os_error()
        );
        ensure!(
            FlushInstructionCache(GetCurrentProcess(), stubs.0, PAGE) != 0,
            "flushing descriptor trampolines: {}",
            io::Error::last_os_error()
        );
    }
    Ok((stubs, originals, patches))
}

fn restore_protection(pages: &[(usize, u32)]) -> Result<()> {
    let mut error = None;
    for &(page, flags) in pages {
        // SAFETY: restores a page whose old flags came from VirtualProtect.
        if unsafe { VirtualProtect(page as *const c_void, PAGE, flags, &mut 0) } == 0 {
            error = Some(io::Error::last_os_error());
        }
    }
    error.map_or(Ok(()), |error| {
        Err(error).context("restoring RHI code page protection")
    })
}

fn apply(patches: &[Patch], sites: &[Site]) -> Result<()> {
    let mut pages = Vec::new();
    for patch in patches {
        let page = patch.target & !(PAGE - 1);
        if pages.iter().any(|&(current, _)| current == page) {
            continue;
        }
        let mut old = 0;
        // SAFETY: all targets are verified to lie in the not-yet-running title's text.
        if unsafe {
            VirtualProtect(
                page as *const c_void,
                PAGE,
                PAGE_EXECUTE_READWRITE,
                &mut old,
            )
        } == 0
        {
            let error = io::Error::last_os_error();
            restore_protection(&pages)?;
            return Err(error).context("unprotecting RHI code page");
        }
        pages.push((page, old));
    }
    // SAFETY: the site pages are writable, and no title thread has started.
    let flushed = unsafe {
        for patch in patches {
            let at = patch.target as *mut u8;
            copy_nonoverlapping(patch.jump.as_ptr(), at, patch.jump.len());
            write_bytes(
                at.add(patch.jump.len()),
                0x90,
                patch.moved - patch.jump.len(),
            );
        }
        let status = FlushInstructionCache(GetCurrentProcess(), null(), 0);
        if status == 0 {
            for (patch, site) in patches.iter().zip(sites) {
                copy_nonoverlapping(
                    site.signature.as_ptr(),
                    patch.target as *mut u8,
                    patch.moved,
                );
            }
            FlushInstructionCache(GetCurrentProcess(), null(), 0);
        }
        status
    };
    restore_protection(&pages)?;
    ensure!(flushed != 0, "flushing RHI code after patching failed");
    Ok(())
}

/// # Safety
/// The title image is mapped and will not execute until after this returns.
pub(super) unsafe fn install_descriptor_check(image: &LoadedImage, hash: &str) -> Result<()> {
    let Some(mode) = std::env::var_os("VICTORY_NRMB_DESCRIPTORS") else {
        return Ok(());
    };
    if mode == "0" {
        return Ok(());
    }
    if (mode != "check" && mode != "hybrid")
        || std::env::var_os("VICTORY_HEAP_SYNC").is_some_and(|value| value == "0")
    {
        eprintln!(
            "NRMB descriptors require VICTORY_NRMB_DESCRIPTORS=check or hybrid and an active legacy scan"
        );
        return Ok(());
    }
    if hash != RETAIL {
        eprintln!("NRMB descriptor check skipped for title hash {hash}");
        return Ok(());
    }
    let sites = sites();
    let (stubs, originals, patches) = match prepare(image, &sites) {
        Ok(prepared) => prepared,
        Err(error) => {
            eprintln!("NRMB descriptor check skipped: {error:#}");
            return Ok(());
        }
    };
    // After this point an OS patching failure stops startup before any title code can run.
    apply(&patches, &sites)?;
    assert!(
        HOOKS
            .set(Hooks {
                image: image.base(),
                originals
            })
            .is_ok()
    );
    std::mem::forget(stubs);
    enable_nrmb_descriptor_check();
    eprintln!(
        "NRMB descriptor check active ({} RHI writers)",
        patches.len()
    );
    Ok(())
}


// Allocation provenance is deliberately separate from descriptor notification.
// The first runtime trial delegates every call, including failure and ring
// recycling, to the original RAGE functions. See the 2026-12-02 ABI study.
type RageAlloc = unsafe extern "system" fn(u8, u8, u64, u64) -> usize;
type RageFree = unsafe extern "system" fn(u8, usize);

struct RageHooks {
    alloc: RageAlloc,
    free: RageFree,
    audit: std::sync::Mutex<RageAudit>,
    next_call: std::sync::atomic::AtomicU64,
    trace: bool,
}

struct RageAudit {
    writer: Option<std::io::BufWriter<std::fs::File>>,
    seq: u64,
}

static RAGE_HOOKS: OnceLock<RageHooks> = OnceLock::new();

impl RageHooks {
    fn call_id(&self) -> u64 {
        self.next_call.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    fn record(&self, call: u64, event: &str, flags: u8, selector: u8,
              bytes: u64, alignment: u64, address: usize) {
        if !self.trace {return;}
        use std::io::Write;
        use windows_sys::Win32::System::Threading::GetCurrentThreadId;
        let mut audit = self.audit.lock().unwrap_or_else(|e| e.into_inner());
        audit.seq += 1;
        let seq = audit.seq;
        let tid = unsafe { GetCurrentThreadId() };
        if let Some(writer) = audit.writer.as_mut() {
            let result = writeln!(writer,
                "{seq},{call},{tid},{event},{flags},{selector},{bytes},{alignment},{address:#x}")
                .and_then(|_| if seq % 256 == 0 { writer.flush() } else { Ok(()) });
            if let Err(error) = result {
                audit.writer = None;
                eprintln!("NRMB RAGE allocation audit stopped: {error}");
            }
        }
    }
}

unsafe extern "system" fn rage_allocate(flags: u8, selector: u8,
                                         bytes: u64, alignment: u64) -> usize {
    let hooks = RAGE_HOOKS.get().expect("RAGE hooks installed before title execution");
    let call = hooks.call_id();
    hooks.record(call, "alloc_begin", flags, selector, bytes, alignment, 0);
    // Native source allocation is decided before any original allocation.
    // A failed contract/capability check leaves the original call intact.
    let replacement=if victory_gpu::nrmb_owned::eligible(flags,selector,bytes,alignment){
        if contracts::buffer_storage_call(){
            victory_gpu::nrmb_owned::allocate(flags,selector,bytes,alignment)
        }else{
            victory_gpu::nrmb_owned::callsite_refused();
            None
        }
    }else{None};
    let address = replacement.unwrap_or_else(||unsafe { (hooks.alloc)(flags, selector, bytes, alignment) });
    victory_gpu::nrmb_rage_allocated(call, flags, selector, bytes, address);
    contracts::allocation(call,flags,selector,bytes,alignment,address);
    hooks.record(call, "alloc_end", flags, selector, bytes, alignment, address);
    address
}

unsafe extern "system" fn rage_free(selector: u8, address: usize) {
    let hooks = RAGE_HOOKS.get().expect("RAGE hooks installed before title execution");
    let call = hooks.call_id();
    // A free is a request, not proof of physical release (ring references).
    victory_gpu::nrmb_rage_freeing(address);
    contracts::freeing(address);
    hooks.record(call, "free_begin", 0, selector, 0, 0, address);
    if !victory_gpu::nrmb_owned::free(selector,address){
        unsafe { (hooks.free)(selector, address) };
    }
    hooks.record(call, "free_end", 0, selector, 0, 0, address);
}

const RAGE_ALLOC_RVA: usize = 0x2474690;
const RAGE_FREE_RVA: usize = 0x1086B0;

fn rage_text(image: &LoadedImage, rva: usize, len: usize) -> Result<&[u8]> {
    let end = rva.checked_add(len).context("RAGE code range overflow")?;
    ensure!(end <= image.info().size_of_image as usize &&
        image.info().sections.iter().any(|section| {
            section.characteristics & IMAGE_SCN_MEM_EXECUTE != 0 &&
            rva >= section.rva as usize &&
            end <= section.rva as usize + section.file_size.min(section.virtual_size) as usize
        }), "RAGE RVA {rva:#x} is outside executable code");
    // The retail image is mapped and remains live throughout installation.
    Ok(unsafe { std::slice::from_raw_parts((image.base() + rva) as *const u8, len) })
}

fn rage_alloc_trampoline(prefix: &[u8], target: usize) -> Result<(Vec<u8>, usize)> {
    ensure!(prefix.len() == 5 && prefix[..4] == [0x4d, 0x85, 0xc0, 0x74],
        "unexpected RAGE allocation TEST/JZ prefix");
    let resume = target + 5;
    let zero = resume.wrapping_add_signed(prefix[4] as i8 as isize);
    ensure!(zero >= resume, "unexpected backward RAGE zero-size branch");
    let mut body = prefix[..3].to_vec();
    // JNZ skips exactly the 14-byte absolute jump; TEST flags are preserved.
    body.extend_from_slice(&[0x75, 14]);
    body.extend_from_slice(&indirect_jump(zero));
    body.extend_from_slice(&indirect_jump(resume));
    Ok((body, zero))
}

fn rage_free_unwind(prefix: &[u8]) -> Result<[u8; 12]> {
    ensure!(prefix.len() == 6 &&
        matches!((prefix[0], prefix[1]), (0x53, 0x56) | (0x56, 0x53)) &&
        prefix[2..5] == [0x48, 0x83, 0xec],
        "unexpected RAGE free PUSH/PUSH/SUB prefix");
    let stack = prefix[5];
    ensure!(stack >= 8 && stack <= 127 && stack % 16 == 8,
        "unexpected RAGE free stack reservation");
    // UNWIND_INFO v1, no handler, 6-byte prologue, 3 unwind slots in reverse
    // order: UWOP_ALLOC_SMALL, UWOP_PUSH_NONVOL, UWOP_PUSH_NONVOL.
    Ok([1, 6, 3, 0, 6, (((stack - 8) / 8) << 4) | 2,
        2, (prefix[1] & 7) << 4, 1, (prefix[0] & 7) << 4, 0, 0])
}

#[repr(C)]
struct RageRuntimeFunction {
    begin: u32,
    end: u32,
    unwind: u32,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn RtlAddFunctionTable(table: *mut RageRuntimeFunction, count: u32, base: u64) -> u8;
}

/// Installs only the allocation/free pair, independently of descriptor mode.
/// The input hash identifies the exact studied executable; the mapped
/// instruction prefixes are also checked before any text is modified.
/// Safety: no title code may run before this returns.
pub(super) unsafe fn install_rage_audit(image: &LoadedImage, hash: &str) -> Result<()> {
    use std::io::Write;
    let Some(path) = std::env::var_os("VICTORY_NRMB_RAGE_AUDIT") else {
        return Ok(());
    };
    if path == "0" || path.is_empty() {
        return Ok(());
    }
    if hash != RETAIL {
        eprintln!("NRMB RAGE allocation audit skipped for title hash {hash}");
        return Ok(());
    }
    ensure!(RAGE_HOOKS.get().is_none(), "RAGE hooks already installed");
    let base = image.base();
    let alloc_target = base + RAGE_ALLOC_RVA;
    let free_target = base + RAGE_FREE_RVA;
    let alloc_prefix = rage_text(image, RAGE_ALLOC_RVA, 5)?;
    let free_prefix = rage_text(image, RAGE_FREE_RVA, 6)?;
    let (alloc_body, zero) = rage_alloc_trampoline(alloc_prefix, alloc_target)?;
    let _ = rage_text(image, zero.checked_sub(base).context("RAGE branch below image")?, 1)?;
    let _ = rage_text(image, RAGE_ALLOC_RVA + 5, 1)?;
    let _ = rage_text(image, RAGE_FREE_RVA + 6, 1)?;
    let unwind = rage_free_unwind(free_prefix)?;
    let mut free_body = free_prefix.to_vec();
    free_body.extend_from_slice(&indirect_jump(free_target + free_prefix.len()));

    let stubs = Stubs::near(base)?;
    let stub = stubs.0 as usize;
    const ALLOC_RELAY: usize = 64;
    const FREE_BODY: usize = 128;
    const FREE_RELAY: usize = 192;
    const FREE_UNWIND: usize = 256;
    let mut patches = Vec::with_capacity(2);
    // Own the rollback bytes independently of the mapped instructions.
    let signatures: [&'static [u8]; 2] = [
        Box::leak(alloc_prefix.to_vec().into_boxed_slice()),
        Box::leak(free_prefix.to_vec().into_boxed_slice()),
    ];
    let sites = [
        Site { name: "RAGE allocate", rva: RAGE_ALLOC_RVA, signature: signatures[0],
            moved: 5, rip_disp: None, wrapper: rage_allocate as *const () as usize },
        Site { name: "RAGE free", rva: RAGE_FREE_RVA, signature: signatures[1],
            moved: 6, rip_disp: None, wrapper: rage_free as *const () as usize },
    ];
    for (site, relay) in sites.iter().zip([ALLOC_RELAY, FREE_RELAY]) {
        let target = base + site.rva;
        let mut jump = [0xe9; 5];
        jump[1..].copy_from_slice(&rel32(target + 5, stub + relay)?);
        patches.push(Patch { target, moved: site.moved, jump });
        unsafe {
            copy_nonoverlapping(indirect_jump(site.wrapper).as_ptr(),
                (stub + relay) as *mut u8, 14);
        }
    }
    unsafe {
        copy_nonoverlapping(alloc_body.as_ptr(), stub as *mut u8, alloc_body.len());
        copy_nonoverlapping(free_body.as_ptr(), (stub + FREE_BODY) as *mut u8, free_body.len());
        copy_nonoverlapping(unwind.as_ptr(), (stub + FREE_UNWIND) as *mut u8, unwind.len());
        let mut old = 0;
        ensure!(VirtualProtect(stubs.0, PAGE, PAGE_EXECUTE_READ, &mut old) != 0,
            "sealing RAGE trampolines: {}", io::Error::last_os_error());
        ensure!(FlushInstructionCache(GetCurrentProcess(), stubs.0, PAGE) != 0,
            "flushing RAGE trampolines: {}", io::Error::last_os_error());
    }

    let trace = path != "summary";
    let writer = if trace {
        let mut writer = std::io::BufWriter::new(std::fs::File::create(&path)
            .context("creating RAGE allocation audit CSV")?);
        writeln!(writer, "seq,call,thread,event,flags,selector,bytes,alignment,address")?;
        writer.flush()?;
        Some(writer)
    } else {None};
    // The free trampoline executes the displaced stack prologue, so it
    // needs unwind metadata. Allocation and relays are stackless leaves.
    let mut function = Box::new(RageRuntimeFunction {
        begin: FREE_BODY as u32,
        end: (FREE_BODY + free_body.len()) as u32,
        unwind: FREE_UNWIND as u32,
    });
    ensure!(unsafe { RtlAddFunctionTable(&mut *function, 1, stub as u64) } != 0,
        "registering RAGE free trampoline unwind information failed");
    // Keep registered metadata and code alive even if patching fails and
    // startup aborts; neither may be freed while the table is registered.
    let _ = Box::leak(function);
    std::mem::forget(stubs);
    let hooks = RageHooks {
        alloc: unsafe { std::mem::transmute::<usize, RageAlloc>(stub) },
        free: unsafe { std::mem::transmute::<usize, RageFree>(stub + FREE_BODY) },
        audit: std::sync::Mutex::new(RageAudit { writer, seq: 0 }),
        next_call: std::sync::atomic::AtomicU64::new(1),
        trace,
    };
    ensure!(RAGE_HOOKS.set(hooks).is_ok(), "RAGE hooks already installed");
    apply(&patches, &sites)?;
    eprintln!("NRMB RAGE allocation/free hooks active (source-owned allocator with explicit fallback; mode {:?})", path);
    Ok(())
}

pub(super) fn finish_rage_audit() {
    use std::io::Write;
    if let Some(hooks) = RAGE_HOOKS.get() {
        let mut audit = hooks.audit.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(writer) = audit.writer.as_mut() {
            if let Err(error) = writer.flush() {
                eprintln!("NRMB RAGE allocation audit final flush failed: {error}");
            }
        }
        eprintln!("NRMB RAGE allocation audit: {} calls, {} detailed events",
            hooks.next_call.load(std::sync::atomic::Ordering::Relaxed).saturating_sub(1), audit.seq);
    }
}

#[cfg(test)]
mod rage_tests {
    use super::*;
    #[test]
    fn allocation_branch_is_relocated_without_register_clobber() {
        let (body, zero) = rage_alloc_trampoline(&[0x4d,0x85,0xc0,0x74,0x20], 0x1000).unwrap();
        assert_eq!(zero, 0x1025);
        assert_eq!(&body[..5], &[0x4d,0x85,0xc0,0x75,14]);
        assert_eq!(&body[5..19], &indirect_jump(0x1025));
        assert_eq!(&body[19..], &indirect_jump(0x1005));
        assert!(rage_alloc_trampoline(&[0x4d,0x85,0xc0,0x75,0x20], 0x1000).is_err());
    }
    #[test]
    fn free_unwind_matches_displaced_stack_operations() {
        assert_eq!(rage_free_unwind(&[0x56,0x53,0x48,0x83,0xec,0x28]).unwrap(),
            [1,6,3,0,6,0x42,2,0x30,1,0x60,0,0]);
        assert!(rage_free_unwind(&[0x56,0x53,0x48,0x83,0xec,0x20]).is_err());
    }
}
