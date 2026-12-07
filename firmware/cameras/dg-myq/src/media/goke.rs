//! The stock GK7102 device and DSP boundary.

use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};

const GET_ENCODER_MODE: u32 = 0x8004_7652;
const GET_FIRMWARE_INFO: u32 = 0x8004_7600;
const READ_ADC: u32 = 0x8004_4102;
const LOAD_FIRMWARE: u32 = 0x7602;
const FIRMWARE_FILE: &str = "/lib/firmware/gk_fw.bin";
const FIRMWARE_SHA256: &str = "cf11de49e70cf4aabcdaaf549bf88be8aa5f2a321b5443c8b9c5c55d474353b5";
const FIRMWARE_FILE_SIZE: usize = 0x1827e0;
const FIRMWARE_BUFFER_SIZE: usize = 0x18a000;
const SECTION_HEADER_SIZE: usize = 24;
const FILE_SECTION_STARTS: [usize; 4] = [0, 0x105b80, 0x1427c8, FIRMWARE_FILE_SIZE];
const DSP_SECTION_STARTS: [usize; 3] = [0, 0x10a000, 0x14a000];
const MEDIA_SHA256: &str = "0652d844b142d10336e504aad775b9566b000527a113960fe5927ac82ca25991";

pub(super) fn verify_media_driver() -> io::Result<()> {
    verified_stock_file("/patch/lib/media.ko", 91_244, MEDIA_SHA256).map(|_| ())
}

pub(super) fn verify_isp_driver() -> io::Result<()> {
    verified_stock_file(
        "/patch/lib/isp.ko",
        18_180,
        "7479a4d252e61903435fad714ecd5ae870203fb53672b31a1d5d06a166ff7ba1",
    )
    .map(|_| ())
}

pub(super) fn stock_tuning() -> io::Result<Vec<u8>> {
    verified_stock_file(
        "/npc/sensors/jxh42.bin",
        138_288,
        "60d74fe617b9325a31ecbd33c4388bfae18227f28cf348c968852470ec1375e0",
    )
}

pub(super) fn stock_application() -> io::Result<Vec<u8>> {
    verified_stock_file(
        "/npc/npc",
        2_675_356,
        "0b76a74f2bb7529e7b4c1892122607117b1c4010cb71938f9b04f12c758f2160",
    )
}

pub(super) fn verified_stock_file(path: &str, size: usize, digest: &str) -> io::Result<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other(format!(
            "expected a regular file at {path}"
        )));
    }
    let mut bytes = Vec::with_capacity(size);
    file.take(size as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() != size || format!("{:x}", Sha256::digest(&bytes)) != digest {
        return Err(io::Error::other(format!(
            "unsupported stock component {path}"
        )));
    }
    Ok(bytes)
}

pub(super) fn open_device(path: &str, flags: i32) -> io::Result<File> {
    let expected = match path {
        "/dev/gk_video" => (248, 0),
        "/dev/gk_fw" => (248, 1),
        "/dev/ai_dev" => (245, 0),
        "/dev/ao_dev" => (245, 1),
        "/dev/adc" => (10, 11),
        _ => return Err(io::Error::other("unknown Goke device")),
    };
    let device = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | flags)
        .open(path)?;
    let metadata = device.metadata()?;
    let device_id = metadata.rdev() as libc::dev_t;
    if !metadata.file_type().is_char_device()
        || (libc::major(device_id), libc::minor(device_id)) != expected
    {
        return Err(io::Error::other(format!("unexpected Goke device {path}")));
    }
    Ok(device)
}

#[derive(Default)]
pub(super) struct AmbientLight(Option<File>);

impl AmbientLight {
    pub(super) fn read(&mut self) -> io::Result<u16> {
        // The stock driver expects one open descriptor across samples.
        let adc = match &self.0 {
            Some(adc) => adc,
            None => self.0.insert(open_device("/dev/adc", 0)?),
        };
        // SAFETY: The verified ADC ioctl uses two words despite its encoded size.
        let mut sample = [0u32, u32::MAX];
        if unsafe { libc::ioctl(adc.as_raw_fd(), READ_ADC as _, sample.as_mut_ptr()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        u16::try_from(sample[1]).map_err(|_| io::Error::other("invalid Goke light sample"))
    }
}

pub fn print_state() -> io::Result<()> {
    verify_media_driver()?;
    let device = open_device("/dev/gk_video", 0)?;
    let mut mode = 0u32;
    // SAFETY: The pinned media driver writes one word into mode.
    let status = unsafe { libc::ioctl(device.as_raw_fd(), GET_ENCODER_MODE as _, &raw mut mode) };
    if status < 0 {
        return Err(io::Error::last_os_error());
    }
    let name = match mode {
        0 => "idle",
        1 => "preview",
        2 => "encoding",
        _ => "unknown",
    };
    println!("Goke encoder mode {mode} ({name})");
    Ok(())
}

fn dsp_loaded(device: &File) -> io::Result<bool> {
    // SAFETY: The matching 108-byte buffer covers the r8850 reply despite the ioctl size field.
    // Map length and section count come first, followed by 24-byte descriptors.
    let mut layout = [0u32; 27];
    let status = unsafe {
        libc::ioctl(
            device.as_raw_fd(),
            GET_FIRMWARE_INFO as _,
            layout.as_mut_ptr(),
        )
    };
    if status < 0 {
        return Err(io::Error::last_os_error());
    }
    if layout[0] as usize != FIRMWARE_BUFFER_SIZE
        || layout[1] as usize != DSP_SECTION_STARTS.len()
        || DSP_SECTION_STARTS
            .iter()
            .enumerate()
            .any(|(index, start)| layout[2 + 6 * index] as usize != *start)
    {
        return Err(io::Error::other("unsupported Goke DSP layout"));
    }
    // The first byte of the final word is the loaded flag on this board.
    Ok(layout[26] & 0xff == 1)
}

pub fn load_dsp() -> io::Result<()> {
    verify_media_driver()?;
    let device = open_device("/dev/gk_fw", 0)?;
    let fd = device.as_raw_fd();
    // SAFETY: device owns the open descriptor for this lock and the upload.
    if unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } < 0 {
        return Err(io::Error::last_os_error());
    }
    if dsp_loaded(&device)? {
        println!("Goke DSP already loaded");
        return Ok(());
    }
    let bytes = verified_stock_file(FIRMWARE_FILE, FIRMWARE_FILE_SIZE, FIRMWARE_SHA256)?;

    // SAFETY: dsp_loaded validated the pinned driver's upload buffer layout.
    let buffer = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            FIRMWARE_BUFFER_SIZE,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd,
            0,
        )
    };
    if buffer == libc::MAP_FAILED {
        return Err(io::Error::last_os_error());
    }
    for (index, destination) in DSP_SECTION_STARTS.into_iter().enumerate() {
        let section = &bytes
            [FILE_SECTION_STARTS[index] + SECTION_HEADER_SIZE..FILE_SECTION_STARTS[index + 1]];
        // SAFETY: The verified layout bounds every section in the mapping.
        // The source is a separate allocation.
        unsafe {
            std::ptr::copy_nonoverlapping(
                section.as_ptr(),
                buffer.cast::<u8>().add(destination),
                section.len(),
            );
        }
    }
    // SAFETY: The pinned driver reads the upload buffer synchronously and takes no argument.
    let load = unsafe { libc::ioctl(fd, LOAD_FIRMWARE as _, 0) };
    let load_error = (load < 0).then(io::Error::last_os_error);
    // SAFETY: This is the original mapping, after the upload request returned.
    let unmap = unsafe { libc::munmap(buffer, FIRMWARE_BUFFER_SIZE) };
    if let Some(error) = load_error {
        return Err(error);
    }
    if unmap < 0 {
        return Err(io::Error::last_os_error());
    }
    if !dsp_loaded(&device)? {
        return Err(io::Error::other(
            "Goke DSP driver did not mark the firmware loaded",
        ));
    }
    println!("Goke DSP firmware loaded");
    Ok(())
}
