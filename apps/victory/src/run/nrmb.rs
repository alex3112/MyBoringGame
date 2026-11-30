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
