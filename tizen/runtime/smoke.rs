//! Offline ARM check launched inside the packaged TizenForge loader by the SDK
//! test host. This standalone test library is never included in the TPK.
use std::{
    io::{self, Write},
    process::{Command, Stdio},
};

fn run(binary: &str, args: &[&str]) -> io::Result<Vec<u8>> {
    let dir = std::env::current_dir()?.join("app/res/app/video/bin");
    let output = Command::new(dir.join(binary))
        .args(args)
        .env_clear()
        .env("PATH", &dir)
        .env("LANG", "C.UTF-8")
        .stdin(Stdio::null())
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "{binary} failed with {}",
            output.status
        )));
    }
    Ok(output.stdout)
}

fn test() -> io::Result<()> {
    let info = run(
        "python3",
        &["-I", "-B", "-S", "app/res/app/video/resolve.py", "--check"],
    )?;
    let version = run("ffmpeg", &["-version"])?;
    if !version.starts_with(b"ffmpeg version 8.1.4") {
        return Err(io::Error::other("Unexpected FFmpeg version"));
    }
    run(
        "ffmpeg",
        &[
            "-nostdin",
            "-v",
            "error",
            "-n",
            "-i",
            "pattern.mp4",
            "-i",
            "silence.m4a",
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-c",
            "copy",
            "-f",
            "mp4",
            "merged.mp4",
        ],
    )?;
    io::stdout().write_all(&info)?;
    io::stdout().flush()
}

#[unsafe(no_mangle)]
pub extern "C" fn tizenforge_app_main(_host: *const std::ffi::c_void) -> i32 {
    match test() {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("ARM video runtime test failed: {error}");
            1
        }
    }
}
