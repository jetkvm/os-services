//! FFmpeg's hardware encoders on Windows and macOS (`encoder.c`), and the
//! probe that finds the ones this computer has.

use crate::{protocol::VideoCodec, video::nv12::Nv12Layout};
use std::ffi::{c_char, c_int, c_void, CString};
use std::{slice, time::Duration, time::Instant};

#[repr(C)]
struct RawEncoder {
    _private: [u8; 0],
}

type PacketFn = extern "C" fn(*mut c_void, *const u8, c_int, c_int);

extern "C" {
    fn ipkvm_encoder_open(
        name: *const c_char,
        width: c_int,
        height: c_int,
        fps: c_int,
        kbps: c_int,
        h264_level: c_int,
        y_stride: *mut c_int,
        uv_offset: *mut c_int,
        uv_stride: *mut c_int,
    ) -> *mut RawEncoder;
    fn ipkvm_encoder_encode(
        encoder: *mut RawEncoder,
        nv12: *const u8,
        length: c_int,
        pts: i64,
        packet: PacketFn,
        context: *mut c_void,
    ) -> c_int;
    fn ipkvm_encoder_set_bitrate(encoder: *mut RawEncoder, kbps: c_int);
    fn ipkvm_encoder_request_keyframe(encoder: *mut RawEncoder);
    fn ipkvm_encoder_close(encoder: *mut RawEncoder);
}

/// One encoded packet: an access unit in Annex B.
pub struct Packet {
    pub data: Vec<u8>,
    pub key: bool,
}

/// An open hardware encoder for NV12 frames of one size.
pub struct Codec {
    raw: *mut RawEncoder,
    /// The NV12 layout that `encode` reads.
    pub layout: Nv12Layout,
    #[cfg(windows)]
    _timer: FineTimer,
}

pub(super) fn limits_intel_h264(codec: VideoCodec) -> bool {
    cfg!(all(target_os = "macos", target_arch = "x86_64")) && codec == VideoCodec::H264
}

/// Keep Intel VideoToolbox within Level 5.1 and the tested 60 Hz encoder rate.
pub(super) fn intel_h264_fps((width, height): (usize, usize), fps: u64) -> u64 {
    let frame = width.div_ceil(16) * height.div_ceil(16);
    fps.min(60).min((983_040 / frame.max(1)) as u64)
}

/// AVC Annex A frame size and processing limits for VideoToolbox High levels.
fn intel_h264_level((width, height): (usize, usize), fps: u64) -> c_int {
    let (columns, rows) = (width.div_ceil(16), height.div_ceil(16));
    let frame = (columns * rows) as u64;
    [
        (30, 1_620, 40_500),
        (31, 3_600, 108_000),
        (32, 5_120, 216_000),
        (40, 8_192, 245_760),
        (42, 8_704, 522_240),
        (50, 22_080, 589_824),
        (51, 36_864, 983_040),
    ]
    .into_iter()
    .find(|&(_, size, rate)| {
        frame <= size && frame * fps <= rate && (columns.max(rows) as u64).pow(2) <= size * 8
    })
    .map_or(51, |(level, _, _)| level)
}

impl Codec {
    /// Opens the FFmpeg encoder `name`, or None when this computer cannot.
    pub fn open(name: &str, (width, height): (usize, usize), fps: u64, kbps: u32) -> Option<Self> {
        let level = if limits_intel_h264(VideoCodec::H264) && name == "h264_videotoolbox" {
            // AutoLevel on Intel can choose a level based only on frame size.
            intel_h264_level((width, height), fps)
        } else {
            0
        };
        let name = CString::new(name).ok()?;
        let (mut y_stride, mut uv_offset, mut uv_stride) = (0, 0, 0);
        let raw = unsafe {
            ipkvm_encoder_open(
                name.as_ptr(),
                width as c_int,
                height as c_int,
                fps as c_int,
                kbps as c_int,
                level,
                &mut y_stride,
                &mut uv_offset,
                &mut uv_stride,
            )
        };
        (!raw.is_null()).then(|| Self {
            raw,
            layout: Nv12Layout {
                width,
                height,
                y_stride: y_stride as usize,
                uv_offset: uv_offset as usize,
                uv_stride: uv_stride as usize,
            },
            #[cfg(windows)]
            _timer: FineTimer::start(),
        })
    }

    /// Encodes one NV12 frame and returns the packets the encoder has ready.
    pub fn encode(&mut self, nv12: &[u8], pts_ms: i64) -> Result<Vec<Packet>, i32> {
        extern "C" fn collect(context: *mut c_void, data: *const u8, size: c_int, key: c_int) {
            let packets = unsafe { &mut *(context as *mut Vec<Packet>) };
            packets.push(Packet {
                data: unsafe { slice::from_raw_parts(data, size as usize) }.to_vec(),
                key: key != 0,
            });
        }
        let mut packets = Vec::new();
        let result = unsafe {
            ipkvm_encoder_encode(
                self.raw,
                nv12.as_ptr(),
                nv12.len() as c_int,
                pts_ms,
                collect,
                &mut packets as *mut Vec<Packet> as *mut c_void,
            )
        };
        if result < 0 {
            return Err(result);
        }
        Ok(packets)
    }

    pub fn set_bitrate(&mut self, kbps: u32) {
        unsafe { ipkvm_encoder_set_bitrate(self.raw, kbps as c_int) };
    }

    /// Makes the next frame an IDR.
    pub fn request_keyframe(&mut self) {
        unsafe { ipkvm_encoder_request_keyframe(self.raw) };
    }
}

impl Drop for Codec {
    fn drop(&mut self) {
        unsafe { ipkvm_encoder_close(self.raw) };
    }
}

/// A 1 ms system timer while an encoder is open. AMF waits for its output
/// in sleeps that end on a timer tick, so at the default tick of 15.6 ms each
/// frame waits about 15 ms. Windows 11 ignores the timer requests of a
/// process that shows no window, as this service does, unless the process
/// opts out of that power saving.
#[cfg(windows)]
struct FineTimer;

#[cfg(windows)]
impl FineTimer {
    fn start() -> Self {
        use winapi::um::{processthreadsapi, timeapi};
        /// PROCESS_POWER_THROTTLING_STATE.
        #[repr(C)]
        struct PowerThrottling {
            version: u32,
            control_mask: u32,
            state_mask: u32,
        }
        const PROCESS_POWER_THROTTLING: u32 = 4;
        const IGNORE_TIMER_RESOLUTION: u32 = 4;
        // Controlled, and off: Windows honors the process's timer requests.
        let mut honor = PowerThrottling {
            version: 1,
            control_mask: IGNORE_TIMER_RESOLUTION,
            state_mask: 0,
        };
        unsafe {
            processthreadsapi::SetProcessInformation(
                processthreadsapi::GetCurrentProcess(),
                PROCESS_POWER_THROTTLING,
                (&raw mut honor).cast(),
                size_of::<PowerThrottling>() as u32,
            );
            timeapi::timeBeginPeriod(1);
        }
        Self
    }
}

#[cfg(windows)]
impl Drop for FineTimer {
    fn drop(&mut self) {
        unsafe { winapi::um::timeapi::timeEndPeriod(1) };
    }
}

/// The encoders to try, in the order of preference.
#[cfg(windows)]
const CANDIDATES: [&str; 6] = [
    "h264_qsv",
    "hevc_qsv",
    "h264_nvenc",
    "hevc_nvenc",
    "h264_amf",
    "hevc_amf",
];
#[cfg(target_os = "macos")]
const CANDIDATES: [&str; 2] = ["h264_videotoolbox", "hevc_videotoolbox"];

/// The first candidate whose name starts with `prefix` that opens and
/// encodes a test frame into one keyframe within a second.
pub fn first_encoder(prefix: &str) -> Option<String> {
    CANDIDATES
        .into_iter()
        .find(|name| name.starts_with(prefix) && encodes_a_keyframe(name))
        .map(str::to_owned)
}

fn encodes_a_keyframe(name: &str) -> bool {
    let Some(mut codec) = Codec::open(name, (1280, 720), 30, 1000) else {
        return false;
    };
    let frame = vec![0; codec.layout.buffer_len()];
    let started = Instant::now();
    let packets = codec.encode(&frame, 0);
    started.elapsed() < Duration::from_secs(1)
        && packets.is_ok_and(|packets| packets.len() == 1 && packets[0].key)
}

#[cfg(all(test, target_os = "macos", target_arch = "x86_64"))]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires an Intel hardware H.264 encoder"]
    fn intel_h264_declares_a_level_that_covers_the_stream_rate() {
        use crate::video::annex_b::extract_parameter_sets;

        for (dimensions, fps, level) in [
            ((1920, 1080), 60, 42),
            ((2560, 1440), 60, 51),
            ((3840, 2160), 30, 51),
        ] {
            assert_eq!(intel_h264_fps(dimensions, 120), fps);
            let mut codec = Codec::open("h264_videotoolbox", dimensions, fps, 8_000)
                .expect("hardware encoder opens");
            let mut frame = vec![128; codec.layout.buffer_len()];
            let packets = codec.encode(&frame, 0).expect("first frame encodes");
            let sets = extract_parameter_sets(VideoCodec::H264, &packets[0].data);
            let sps = sets
                .windows(8)
                .find(|bytes| bytes.starts_with(&[0, 0, 0, 1]) && bytes[4] & 0x1f == 7)
                .expect("keyframe contains an SPS");
            assert_eq!(sps[7], level, "{dimensions:?} at {fps} fps");
            let mut followups = 0;
            for index in 1..8 {
                frame[..codec.layout.uv_offset].fill(128 + index);
                followups += codec
                    .encode(&frame, i64::from(index) * 1000 / fps as i64)
                    .expect("subsequent frames encode")
                    .len();
            }
            assert!(followups > 0, "{dimensions:?} at {fps} fps stalled");
        }
    }

    #[test]
    #[ignore = "requires an Intel hardware H.264 encoder"]
    fn intel_h264_falls_back_when_explicit_level_fails() {
        let name = CString::new("h264_videotoolbox").unwrap();
        let (mut y_stride, mut uv_offset, mut uv_stride) = (0, 0, 0);
        let raw = unsafe {
            ipkvm_encoder_open(
                name.as_ptr(),
                1280,
                720,
                30,
                2_000,
                99,
                &mut y_stride,
                &mut uv_offset,
                &mut uv_stride,
            )
        };
        assert!(!raw.is_null(), "fallback open should succeed");
        let mut codec = Codec {
            raw,
            layout: Nv12Layout {
                width: 1280,
                height: 720,
                y_stride: y_stride as usize,
                uv_offset: uv_offset as usize,
                uv_stride: uv_stride as usize,
            },
        };
        let frame = vec![128; codec.layout.buffer_len()];
        let packets = codec.encode(&frame, 0).expect("fallback encoder encodes");
        assert!(packets.iter().any(|packet| packet.key));
    }
}
