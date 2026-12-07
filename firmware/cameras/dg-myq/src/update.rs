//! Bounded update payload preparation. The boot image owns this code and validates every override.
use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

const MAX_COMPRESSED: u64 = 352 * 1024;
const MAX_EXECUTABLE: u64 = 1024 * 1024;

fn open_payload(path: &Path) -> io::Result<File> {
    let file = File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("invalid update payload"));
    }
    Ok(file)
}

fn payload(file: &File) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(MAX_COMPRESSED + 1).read_to_end(&mut bytes)?;
    if bytes.is_empty() || bytes.len() as u64 > MAX_COMPRESSED {
        return Err(io::Error::other("update payload size is out of bounds"));
    }
    Ok(bytes)
}

pub fn digest(path: &Path) -> io::Result<()> {
    println!("{:x}", Sha256::digest(payload(&open_payload(path)?)?));
    Ok(())
}

fn bounded_decode(input: impl Read) -> io::Result<Vec<u8>> {
    let mut executable = Vec::new();
    input
        .take(MAX_EXECUTABLE + 1)
        .read_to_end(&mut executable)?;
    Ok(executable)
}

#[cfg(target_os = "linux")]
fn decode_xz(mut input: File) -> io::Result<Vec<u8>> {
    use std::io::Seek;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    input.rewind()?;
    let mut decoder = Command::new("/oyc/xzminidec");
    decoder.stdin(input).stdout(Stdio::piped());
    // SAFETY: The pre-exec hook makes only setrlimit calls and uses stack-local data.
    // The decoder caps its dictionary at 4 MiB.
    unsafe {
        decoder.pre_exec(|| {
            for (resource, maximum) in [(libc::RLIMIT_AS, 12 * 1024 * 1024), (libc::RLIMIT_CPU, 10)]
            {
                let limits = libc::rlimit {
                    rlim_cur: maximum,
                    rlim_max: maximum,
                };
                if libc::setrlimit(resource, &raw const limits) < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    let mut child = decoder.spawn()?;
    let result = bounded_decode(child.stdout.take().expect("piped decoder output"));
    let success = child.wait()?.success();
    let executable = result?;
    if !success {
        return Err(io::Error::other("xz update decompression failed"));
    }
    Ok(executable)
}

#[cfg(not(target_os = "linux"))]
fn decode_xz(_: File) -> io::Result<Vec<u8>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "xz updates require the camera's Linux decoder",
    ))
}

pub fn unpack(input: &Path, output: &Path) -> io::Result<()> {
    let file = open_payload(input)?;
    let compressed = payload(&file)?;
    let executable = if compressed.starts_with(b"\xfd7zXZ\0") {
        decode_xz(file)?
    } else {
        bounded_decode(GzDecoder::new(compressed.as_slice()))?
    };
    if executable.len() as u64 > MAX_EXECUTABLE || !executable.starts_with(b"\x7fELF\x01\x01\x01") {
        return Err(io::Error::other("expected a bounded ELF32 daemon"));
    }
    OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o700)
        .open(output)?
        .write_all(&executable)
}
