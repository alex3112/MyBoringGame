//! Native dependency of a rewritten game EXE. This library never launches
//! victory.exe and never maps the game's executable as a second DLL image.
#[cfg(windows)]
#[path = "../../../apps/victory/src/run.rs"]
mod run;

#[derive(Clone, Copy)]
enum Unimplemented {
    Trap,
    Zero,
}
#[derive(Clone, Copy)]
enum Console {
    SeriesX,
    SeriesS,
}

#[cfg(windows)]
fn enter() -> anyhow::Result<u32> {
    use anyhow::Context;
    let exe = std::env::current_exe()?;
    let dir = exe.parent().context("native executable directory")?;
    // Called at the EXE bootstrap, after the OS loader lock is released and
    // before original game code, callbacks, logging or worker threads run.
    for (key, value) in [
        ("VICTORY_PC_MEMORY", "1"),
        ("VICTORY_USAGE_PLACEMENT", "1"),
        ("VICTORY_NRMB_VRAM", "1"),
        ("VICTORY_NRMB_RING", "1"),
        ("VICTORY_NRMB_DESCRIPTORS", "check"),
        ("VICTORY_NRMB_EARLY_ALLOC", "1"),
        ("VICTORY_NRMB_NATIVE_READ", "1"),
        ("VICTORY_VUM_PHYSICAL", "0"),
        ("VICTORY_INPLACE", "0"),
        ("VICTORY_FG", "0"),
    ] {
        if std::env::var_os(key).is_none() {
            // SAFETY: single-threaded bootstrap before title initialization.
            unsafe {
                std::env::set_var(key, value);
            }
        }
    }
    let sidecar = dir.join("game-pc.toml");
    if std::env::var_os("VICTORY_CONFIG").is_none_or(|v| v.is_empty()) && sidecar.is_file() {
        unsafe {
            std::env::set_var("VICTORY_CONFIG", sidecar);
        }
    }
    if std::env::var_os("VICTORY_GAME_DIR").is_none() {
        unsafe {
            std::env::set_var("VICTORY_GAME_DIR", dir);
        }
    }
    victory_core::logging::init("info");
    victory_hle::runtime::set_title_args(std::env::args().skip(1).collect());
    let restored = victory_loader::native::restore(std::fs::read(&exe)?)?;
    let info = victory_pe::ImageInfo::parse(&restored.bytes)?;
    let hash = restored.hash;
    drop(restored);
    // SAFETY: restored original identity was verified; this transformed EXE
    // is the current process image. Its original TLS callbacks are disabled
    // on disk and no original entry instruction has executed yet.
    let image = unsafe { victory_loader::LoadedImage::current_executable(info, exe.clone()) }?;
    let validate_only = std::env::var_os("VICTORY_NATIVE_VALIDATE").is_some_and(|v| v == "1");
    run::run_native(&exe, image, hash, validate_only)
}

/// Called only by the generated native EXE entry, outside DllMain.
#[cfg(windows)]
#[unsafe(no_mangle)]
pub extern "system" fn GamePcEntry() -> u32 {
    let result = std::panic::catch_unwind(enter);
    let message = match result {
        Ok(Ok(code)) => return code,
        Ok(Err(error)) => format!("Native game initialization failed: {error:#}"),
        Err(_) => "Native game initialization panicked; see stderr".to_owned(),
    };
    eprintln!("{message}");
    if let Ok(exe) = std::env::current_exe() {
        let report = exe.with_file_name("game-pc-startup-error.txt");
        if victory_core::ensure_outside_repo(&report).is_ok() {
            let _ = std::fs::write(report, message);
        }
    }
    1
}
