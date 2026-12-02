//! Execute only synthetic code: validate real Windows EXE loading, the PC
//! dependency, the entry trampoline, and transfer to the unchanged entry.
#![cfg(windows)]
use std::process::Command;

fn compile(source: &std::path::Path, output: &std::path::Path, args: &[&str]) {
    let result = Command::new("rustc")
        .arg("--edition=2024")
        .arg(source)
        .args(args)
        .arg("-o")
        .arg(output)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
fn windows_runs_the_rewritten_image_and_its_original_entry() {
    let dir = tempfile::tempdir().unwrap();
    let original = dir.path().join("fixture.exe");
    let source = dir.path().join("fixture.rs");
    std::fs::write(
        &source,
        r#"
#![no_std]
#![no_main]
#[panic_handler] fn panic(_: &core::panic::PanicInfo<'_>) -> ! { loop {} }
#[unsafe(no_mangle)] pub extern "system" fn FixtureEntry() -> u32 { 42 }
"#,
    )
    .unwrap();
    compile(
        &source,
        &original,
        &[
            "-C",
            "panic=abort",
            "-C",
            "link-arg=/ENTRY:FixtureEntry",
            "-C",
            "link-arg=/SUBSYSTEM:CONSOLE",
            "-C",
            "link-arg=/NODEFAULTLIB",
            "-C",
            "link-arg=/FILEALIGN:1024",
        ],
    );
    let dll = dir.path().join(victory_loader::native::RUNTIME_DLL);
    let dependency = dir.path().join("dependency.rs");
    std::fs::write(
        &dependency,
        r#"
#[link(name="kernel32")]
unsafe extern "system" { fn GetModuleHandleW(name:*const u16) -> *mut core::ffi::c_void; }
#[unsafe(no_mangle)] pub extern "system" fn GamePcEntry() -> u32 {
    let rva:usize=std::env::var("PC_FIXTURE_ENTRY").unwrap().parse().unwrap();
    let base=unsafe {GetModuleHandleW(core::ptr::null())} as usize;
    println!("synthetic native main: {}",std::env::current_exe().unwrap().display());
    let entry:unsafe extern "system" fn()->u32=unsafe {core::mem::transmute(base+rva)};
    unsafe {entry()}
}
"#,
    )
    .unwrap();
    compile(
        &dependency,
        &dll,
        &["--crate-type=cdylib", "-C", "panic=abort"],
    );
    let native = victory_loader::native::rewrite(&std::fs::read(original).unwrap()).unwrap();
    let rewritten = dir.path().join("fixture-pc.exe");
    std::fs::write(&rewritten, &native.bytes).unwrap();
    let result = Command::new(&rewritten)
        .env("PC_FIXTURE_ENTRY", native.original_entry.to_string())
        .output()
        .unwrap();
    assert_eq!(
        result.status.code(),
        Some(42),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(String::from_utf8_lossy(&result.stdout).contains("fixture-pc.exe"));
}
