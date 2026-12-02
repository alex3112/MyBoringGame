//! Relink a supplied image as the process executable, not as a loaded DLL.
//! The PC service library is a native dependency; no launcher process is used.
use anyhow::{Context, Result, bail, ensure};
use victory_pe::{ImageInfo, layout};

const META: &[u8; 8] = b"PCNATV01";
const END: &[u8; 8] = b"PCEND001";
pub const RUNTIME_DLL: &str = "game_pc_runtime.dll";

fn u16_at(b: &[u8], at: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(
        b.get(at..at + 2).context("truncated u16")?.try_into()?,
    ))
}
fn u32_at(b: &[u8], at: usize) -> Result<u32> {
    layout::read_u32(b, at).context("truncated u32")
}
fn u64_at(b: &[u8], at: usize) -> Result<u64> {
    layout::read_u64(b, at).context("truncated u64")
}
fn put16(b: &mut [u8], at: usize, n: u16) {
    b[at..at + 2].copy_from_slice(&n.to_le_bytes());
}
fn put32(b: &mut [u8], at: usize, n: u32) {
    b[at..at + 4].copy_from_slice(&n.to_le_bytes());
}
fn put64(b: &mut [u8], at: usize, n: u64) {
    b[at..at + 8].copy_from_slice(&n.to_le_bytes());
}
fn aligned(n: usize, alignment: usize) -> Result<usize> {
    ensure!(alignment.is_power_of_two(), "invalid PE alignment");
    n.checked_next_multiple_of(alignment)
        .context("alignment overflow")
}
fn append(b: &mut Vec<u8>, value: &[u8], alignment: usize) -> Result<usize> {
    b.resize(aligned(b.len(), alignment)?, 0);
    let at = b.len();
    b.extend_from_slice(value);
    Ok(at)
}
fn directory(b: &mut [u8], index: usize, rva: u32, size: u32) -> Result<()> {
    let at = layout::data_directory_offset(b, index).context("missing PE directory")?;
    put32(b, at, rva);
    put32(b, at + 4, size);
    Ok(())
}

pub struct NativeImage {
    pub bytes: Vec<u8>,
    pub original_hash: blake3::Hash,
    pub original_entry: u32,
    pub windows_entry: u32,
}

/// Keeps original section RVAs/file offsets, code, exports and static TLS.
/// Only bootstrap imports execute before the service library binds title imports.
pub fn rewrite(original: &[u8]) -> Result<NativeImage> {
    let prepared = crate::prepare(original)?;
    let info = &prepared.info;
    ensure!(
        !info.is_dll() && info.entry_rva != 0,
        "expected an executable with an entry point"
    );
    ensure!(info.machine == 0x8664, "only AMD64 is supported");
    ensure!(
        !info.sections.iter().any(|s| s.name == ".pcboot"),
        "image is already transformed"
    );
    let fh = layout::file_header_offset(original).context("file header")?;
    let opt = layout::optional_header_offset(original).context("optional header")?;
    let headers = u32_at(original, opt + 60)? as usize;
    let table = opt + u16_at(original, fh + 16)? as usize;
    let next = table + info.sections.len() * 40;
    let first = info
        .sections
        .iter()
        .filter(|s| s.file_size != 0)
        .map(|s| s.file_offset as usize)
        .min()
        .context("no file sections")?;
    ensure!(
        next + 40 <= headers && next + 40 <= first,
        "no spare section header; refusing to move original sections"
    );
    ensure!(headers <= original.len(), "invalid header size");
    let file_alignment = u32_at(original, opt + 36)? as usize;
    let section_alignment = u32_at(original, opt + 32)? as usize;
    let rva = aligned(info.size_of_image as usize, section_alignment)?;
    ensure!(
        rva < i32::MAX as usize,
        "image too large for bootstrap relative addressing"
    );
    let raw = aligned(original.len(), file_alignment)?;

    // Save just the bytes changed by preparation outside the headers, plus
    // the original headers. This restores identity without a second image.
    let mut patches = vec![(0usize, original[..headers].to_vec())];
    let mut at = headers;
    while at < original.len() {
        if original[at] == prepared.bytes[at] {
            at += 1;
            continue;
        }
        let start = at;
        while at < original.len() && original[at] != prepared.bytes[at] {
            at += 1;
        }
        patches.push((start, original[start..at].to_vec()));
    }
    let mut metadata = Vec::new();
    metadata.extend_from_slice(META);
    metadata.extend_from_slice(&(original.len() as u64).to_le_bytes());
    metadata.extend_from_slice(prepared.original_hash.as_bytes());
    metadata.extend_from_slice(&(patches.len() as u32).to_le_bytes());
    for (offset, bytes) in patches {
        metadata.extend_from_slice(&(offset as u64).to_le_bytes());
        metadata.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        metadata.extend_from_slice(&bytes);
    }

    let mut payload = vec![0u8; 32];
    let ilt = append(&mut payload, &[0; 32], 8)?;
    let iat = append(&mut payload, &[0; 32], 8)?;
    let dll = append(&mut payload, format!("{RUNTIME_DLL}\0").as_bytes(), 1)?;
    let kernel = append(&mut payload, b"KERNEL32.dll\0", 1)?;
    let bootstrap = append(&mut payload, b"\0\0GamePcEntry\0", 2)?;
    let exit = append(&mut payload, b"\0\0ExitProcess\0", 2)?;
    let imports = append(&mut payload, &[0; 60], 4)?;
    let unwind = append(&mut payload, &[1, 4, 1, 0, 4, 0x42, 0, 0], 4)?;
    let exception = layout::data_directory_offset(original, layout::dir::EXCEPTION)
        .context("exception directory")?;
    let old_rva = u32_at(original, exception)?;
    let old_size = u32_at(original, exception + 4)? as usize;
    ensure!(old_size % 12 == 0, "invalid exception table size");
    let old = if old_size == 0 {
        &[][..]
    } else {
        let offset = info
            .rva_to_file_offset(old_rva)
            .context("exception table not file backed")? as usize;
        original
            .get(offset..offset + old_size)
            .context("truncated exception table")?
    };
    let pdata = append(&mut payload, old, 4)?;
    payload.extend_from_slice(&(rva as u32).to_le_bytes());
    payload.extend_from_slice(&((rva + 19) as u32).to_le_bytes());
    payload.extend_from_slice(&((rva + unwind) as u32).to_le_bytes());
    for (index, symbol) in [(0usize, bootstrap), (16usize, exit)] {
        put64(&mut payload, ilt + index, (rva + symbol) as u64);
        put64(&mut payload, iat + index, (rva + symbol) as u64);
    }
    for (offset, name, index) in [(imports, dll, 0usize), (imports + 20, kernel, 16usize)] {
        put32(&mut payload, offset, (rva + ilt + index) as u32);
        put32(&mut payload, offset + 12, (rva + name) as u32);
        put32(&mut payload, offset + 16, (rva + iat + index) as u32);
    }
    // Win64 entry: shadow space, call native dependency, ExitProcess(result).
    let code = [
        0x48, 0x83, 0xec, 0x28, 0xff, 0x15, 0, 0, 0, 0, 0x89, 0xc1, 0xff, 0x15, 0, 0, 0, 0, 0xcc,
    ];
    payload[..code.len()].copy_from_slice(&code);
    let rel =
        |slot: usize, next: usize| -> Result<i32> { Ok(i32::try_from(slot as i64 - next as i64)?) };
    payload[6..10].copy_from_slice(&rel(iat, 10)?.to_le_bytes());
    payload[14..18].copy_from_slice(&rel(iat + 16, 18)?.to_le_bytes());

    let virtual_size = payload.len();
    let raw_size = aligned(virtual_size, file_alignment)?;
    let image_size = aligned(rva + virtual_size, section_alignment)?;
    ensure!(
        image_size <= u32::MAX as usize && raw + raw_size <= u32::MAX as usize,
        "PE size overflow"
    );
    let mut bytes = prepared.bytes;
    put16(&mut bytes, fh + 2, u16::try_from(info.sections.len() + 1)?);
    put16(
        &mut bytes,
        fh + 18,
        info.characteristics & !layout::file_flags::DLL,
    );
    put32(&mut bytes, opt + 16, rva as u32);
    put32(&mut bytes, opt + 56, image_size as u32);
    // Console subsystem during bring-up, so bootstrap errors stay visible.
    put16(&mut bytes, opt + 68, layout::subsystem::WINDOWS_CUI);
    put16(
        &mut bytes,
        opt + 70,
        info.dll_characteristics
            & !(layout::dll_flags::FORCE_INTEGRITY | layout::dll_flags::APPCONTAINER),
    );
    bytes[next..next + 40].fill(0);
    bytes[next..next + 8].copy_from_slice(b".pcboot\0");
    put32(&mut bytes, next + 8, virtual_size as u32);
    put32(&mut bytes, next + 12, rva as u32);
    put32(&mut bytes, next + 16, raw_size as u32);
    put32(&mut bytes, next + 20, raw as u32);
    put32(&mut bytes, next + 36, 0x60000020); // code, execute/read; never RWX
    directory(&mut bytes, layout::dir::IMPORT, (rva + imports) as u32, 60)?;
    directory(&mut bytes, layout::dir::IAT, (rva + iat) as u32, 32)?;
    directory(
        &mut bytes,
        layout::dir::EXCEPTION,
        (rva + pdata) as u32,
        (old_size + 12) as u32,
    )?;
    directory(&mut bytes, 4, 0, 0)?; // the transformed image is unsigned
    directory(&mut bytes, 13, 0, 0)?; // title delay slots are rebound eagerly
    bytes.resize(raw, 0);
    bytes.extend_from_slice(&payload);
    bytes.resize(raw + raw_size, 0);
    let metadata_at = bytes.len();
    bytes.extend_from_slice(&metadata);
    bytes.extend_from_slice(END);
    bytes.extend_from_slice(&(metadata_at as u64).to_le_bytes());
    bytes.extend_from_slice(&(metadata.len() as u64).to_le_bytes());
    // Verify that metadata can restore every byte and the output is still EXE.
    let restored = restore(bytes.clone())?;
    ensure!(
        restored.bytes == original,
        "original identity round trip failed"
    );
    let output = ImageInfo::parse(&bytes)?;
    ensure!(
        !output.is_dll() && output.entry_rva == rva as u32,
        "invalid transformed executable"
    );
    Ok(NativeImage {
        bytes,
        original_hash: prepared.original_hash,
        original_entry: info.entry_rva,
        windows_entry: rva as u32,
    })
}

pub struct RestoredImage {
    pub bytes: Vec<u8>,
    pub hash: blake3::Hash,
}

/// Recover original metadata in memory, never loading a second game image.
pub fn restore(mut bytes: Vec<u8>) -> Result<RestoredImage> {
    ensure!(bytes.len() >= 24, "missing native footer");
    let footer = bytes.len() - 24;
    ensure!(&bytes[footer..footer + 8] == END, "not a native PC image");
    let offset = usize::try_from(u64_at(&bytes, footer + 8)?)?;
    let len = usize::try_from(u64_at(&bytes, footer + 16)?)?;
    ensure!(
        offset.checked_add(len) == Some(footer),
        "invalid metadata extent"
    );
    let metadata = bytes
        .get(offset..footer)
        .context("metadata outside image")?
        .to_vec();
    ensure!(
        metadata.get(..8) == Some(META.as_slice()),
        "invalid metadata version"
    );
    let original_len = usize::try_from(u64_at(&metadata, 8)?)?;
    ensure!(original_len <= offset, "invalid original length");
    let expected: [u8; 32] = metadata.get(16..48).context("missing hash")?.try_into()?;
    let count = u32_at(&metadata, 48)? as usize;
    ensure!(count <= 65536, "too many restore patches");
    bytes.truncate(original_len);
    let mut cursor = 52usize;
    for _ in 0..count {
        let target = usize::try_from(u64_at(&metadata, cursor)?)?;
        let length = u32_at(&metadata, cursor + 8)? as usize;
        cursor = cursor.checked_add(12).context("patch overflow")?;
        let end = cursor.checked_add(length).context("patch size overflow")?;
        let to = target
            .checked_add(length)
            .context("patch address overflow")?;
        bytes
            .get_mut(target..to)
            .context("restore patch outside original")?
            .copy_from_slice(
                metadata
                    .get(cursor..end)
                    .context("truncated restore patch")?,
            );
        cursor = end;
    }
    ensure!(cursor == metadata.len(), "trailing restore data");
    let hash = blake3::hash(&bytes);
    if hash.as_bytes() != &expected {
        bail!("native image original identity mismatch");
    }
    Ok(RestoredImage { bytes, hash })
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    #[test]
    fn own_executable_round_trips_and_keeps_code() {
        let original = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        let native = rewrite(&original).unwrap();
        let before = ImageInfo::parse(&original).unwrap();
        let after = ImageInfo::parse(&native.bytes).unwrap();
        assert_eq!(after.sections.len(), before.sections.len() + 1);
        assert_eq!(after.import_count(), 2);
        for s in &before.sections {
            if s.characteristics & 0x20000000 != 0 {
                let a = s.file_offset as usize;
                let z = a + s.file_size as usize;
                assert_eq!(&original[a..z], &native.bytes[a..z]);
            }
        }
        assert_eq!(restore(native.bytes).unwrap().bytes, original);
    }
    #[test]
    fn rejects_truncated_and_tampered_images() {
        assert!(restore(vec![0; 24]).is_err());
        let original = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        let mut native = rewrite(&original).unwrap().bytes;
        let info = ImageInfo::parse(&original).unwrap();
        let code = info
            .sections
            .iter()
            .find(|s| s.characteristics & 0x20000000 != 0)
            .unwrap();
        native[code.file_offset as usize] ^= 1;
        assert!(restore(native).is_err());
    }
}
