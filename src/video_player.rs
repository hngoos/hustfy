use hustfy_lib::state::{find_binary, lock_unpoison, ScopedJob, CREATE_NO_WINDOW};
use hustfy_lib::video_tools::{build_preview_args, VideoTimeline};
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

pub struct DecodedFrame {
    pub timeline_pos: f64,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

const PREVIEW_MAX_W: u32 = 720;
const PREVIEW_FPS: u32 = 24;

#[cfg(windows)]
mod winmm_audio {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    const WAVE_FORMAT_PCM: u16 = 1;
    const WAVE_MAPPER: u32 = u32::MAX;
    const WHDR_DONE: u32 = 0x0000_0001;
    const WHDR_PREPARED: u32 = 0x0000_0002;
    const SLOTS: usize = 4;
    pub const CHUNK_BYTES: usize = 15_360; // ~80ms at 48kHz stereo s16le

    #[repr(C)]
    struct WaveFormatEx {
        w_format_tag: u16,
        n_channels: u16,
        n_samples_per_sec: u32,
        n_avg_bytes_per_sec: u32,
        n_block_align: u16,
        w_bits_per_sample: u16,
        cb_size: u16,
    }

    #[repr(C)]
    struct WaveHdr {
        lp_data: *mut u8,
        dw_buffer_length: u32,
        dw_bytes_recorded: u32,
        dw_user: usize,
        dw_flags: u32,
        dw_loops: u32,
        lp_next: *mut c_void,
        reserved: usize,
    }

    #[link(name = "winmm")]
    extern "system" {
        fn waveOutOpen(
            phwo: *mut *mut c_void,
            u_device_id: u32,
            pwfx: *const WaveFormatEx,
            dw_callback: usize,
            dw_instance: usize,
            fdw_open: u32,
        ) -> u32;
        fn waveOutPrepareHeader(hwo: *mut c_void, pwh: *mut WaveHdr, cbwh: u32) -> u32;
        fn waveOutWrite(hwo: *mut c_void, pwh: *mut WaveHdr, cbwh: u32) -> u32;
        fn waveOutUnprepareHeader(hwo: *mut c_void, pwh: *mut WaveHdr, cbwh: u32) -> u32;
        fn waveOutReset(hwo: *mut c_void) -> u32;
        fn waveOutClose(hwo: *mut c_void) -> u32;
    }

    struct Slot {
        hdr: Box<WaveHdr>,
        buf: Box<[u8; CHUNK_BYTES]>,
        in_flight: bool,
    }

    pub struct WinmmAudioOut {
        handle: *mut c_void,
        slots: Vec<Slot>,
        next_slot: usize,
    }

    impl WinmmAudioOut {
        pub fn open() -> Option<Self> {
            let fmt = WaveFormatEx {
                w_format_tag: WAVE_FORMAT_PCM,
                n_channels: 2,
                n_samples_per_sec: 48_000,
                n_avg_bytes_per_sec: 48_000 * 4,
                n_block_align: 4,
                w_bits_per_sample: 16,
                cb_size: 0,
            };
            let mut hwo: *mut c_void = std::ptr::null_mut();
            let rc = unsafe { waveOutOpen(&mut hwo, WAVE_MAPPER, &fmt, 0, 0, 0) };
            if rc != 0 || hwo.is_null() {
                return None;
            }
            let mut slots = Vec::with_capacity(SLOTS);
            for _ in 0..SLOTS {
                let mut buf = Box::new([0u8; CHUNK_BYTES]);
                let hdr = Box::new(WaveHdr {
                    lp_data: buf.as_mut_ptr(),
                    dw_buffer_length: CHUNK_BYTES as u32,
                    dw_bytes_recorded: 0,
                    dw_user: 0,
                    dw_flags: 0,
                    dw_loops: 0,
                    lp_next: std::ptr::null_mut(),
                    reserved: 0,
                });
                slots.push(Slot {
                    hdr,
                    buf,
                    in_flight: false,
                });
            }
            Some(Self {
                handle: hwo,
                slots,
                next_slot: 0,
            })
        }

        pub fn write_chunk(&mut self, data: &[u8], stop: &AtomicBool) {
            if data.is_empty() || stop.load(Ordering::Acquire) {
                return;
            }
            let idx = self.next_slot;
            self.next_slot = (self.next_slot + 1) % self.slots.len();
            let slot = &mut self.slots[idx];
            if slot.in_flight {
                while !stop.load(Ordering::Acquire) {
                    let flags = unsafe { std::ptr::read_volatile(&slot.hdr.dw_flags) };
                    if (flags & WHDR_DONE) != 0 {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(4));
                }
                if (slot.hdr.dw_flags & WHDR_PREPARED) != 0 {
                    unsafe {
                        let _ = waveOutUnprepareHeader(
                            self.handle,
                            slot.hdr.as_mut(),
                            std::mem::size_of::<WaveHdr>() as u32,
                        );
                    }
                }
                slot.in_flight = false;
            }
            if stop.load(Ordering::Acquire) {
                return;
            }
            let len = data.len().min(CHUNK_BYTES);
            slot.buf[..len].copy_from_slice(&data[..len]);
            slot.hdr.lp_data = slot.buf.as_mut_ptr();
            slot.hdr.dw_buffer_length = len as u32;
            slot.hdr.dw_flags = 0;
            let sz = std::mem::size_of::<WaveHdr>() as u32;
            unsafe {
                if waveOutPrepareHeader(self.handle, slot.hdr.as_mut(), sz) == 0 {
                    if waveOutWrite(self.handle, slot.hdr.as_mut(), sz) == 0 {
                        slot.in_flight = true;
                    } else {
                        let _ = waveOutUnprepareHeader(self.handle, slot.hdr.as_mut(), sz);
                    }
                }
            }
        }

        pub fn drain(&mut self, stop: &AtomicBool) {
            for slot in &mut self.slots {
                if slot.in_flight {
                    while !stop.load(Ordering::Acquire) {
                        let flags = unsafe { std::ptr::read_volatile(&slot.hdr.dw_flags) };
                        if (flags & WHDR_DONE) != 0 {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
            }
        }
    }

    impl Drop for WinmmAudioOut {
        fn drop(&mut self) {
            unsafe {
                let _ = waveOutReset(self.handle);
                let sz = std::mem::size_of::<WaveHdr>() as u32;
                for slot in &mut self.slots {
                    if (slot.hdr.dw_flags & WHDR_PREPARED) != 0 || slot.in_flight {
                        let _ = waveOutUnprepareHeader(self.handle, slot.hdr.as_mut(), sz);
                    }
                }
                let _ = waveOutClose(self.handle);
            }
        }
    }
}

struct SessionHandles {
    stop: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    latest_frame: Arc<Mutex<Option<DecodedFrame>>>,
    video_job: Option<ScopedJob>,
    audio_job: Option<ScopedJob>,
    video_child: Arc<Mutex<Option<Child>>>,
    audio_child: Arc<Mutex<Option<Child>>>,
    video_thread: Option<JoinHandle<()>>,
    audio_thread: Option<JoinHandle<()>>,
}

pub struct VideoPlayer {
    session: Option<SessionHandles>,
}

impl Default for VideoPlayer {
    fn default() -> Self {
        Self::new()
    }
}

impl VideoPlayer {
    pub fn new() -> Self {
        Self { session: None }
    }

    pub fn is_playing(&self) -> bool {
        self.session
            .as_ref()
            .is_some_and(|s| !s.finished.load(Ordering::Acquire))
    }

    pub fn start(&mut self, timeline: &VideoTimeline, start_t: f64) -> Result<(), String> {
        self.stop();
        let ffmpeg = find_binary("ffmpeg")
            .ok_or("FFmpeg not found. Install FFmpeg in Settings → Updates.")?;
        let (v_args, a_args, out_w, out_h) =
            build_preview_args(timeline, start_t, PREVIEW_MAX_W, PREVIEW_FPS)
                .ok_or("Add a video clip first")?;

        let stop = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let latest_frame = Arc::new(Mutex::new(None));
        let start_clock = Instant::now();
        let frame_bytes = (out_w as usize) * (out_h as usize) * 4;
        let has_audio = timeline.has_any_audible_audio();

        // Spawn video FFmpeg process
        let mut v_cmd = Command::new(&ffmpeg);
        #[cfg(windows)]
        v_cmd.creation_flags(CREATE_NO_WINDOW);
        v_cmd.args(&v_args)
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut v_proc = v_cmd
            .spawn()
            .map_err(|e| format!("Failed to start preview decoder: {}", e))?;
        let v_job = ScopedJob::new();
        #[cfg(windows)]
        if let Some(ref j) = v_job {
            use std::os::windows::io::AsRawHandle;
            j.assign_handle(v_proc.as_raw_handle() as isize);
        }
        let v_stdout = v_proc.stdout.take();
        let video_child = Arc::new(Mutex::new(Some(v_proc)));

        // Optional audio FFmpeg process
        let (audio_job, audio_child, a_stdout) = if has_audio {
            let mut a_cmd = Command::new(&ffmpeg);
            #[cfg(windows)]
            a_cmd.creation_flags(CREATE_NO_WINDOW);
            a_cmd
                .args(&a_args)
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            match a_cmd.spawn() {
                Ok(mut ap) => {
                    let aj = ScopedJob::new();
                    #[cfg(windows)]
                    if let Some(ref j) = aj {
                        use std::os::windows::io::AsRawHandle;
                        j.assign_handle(ap.as_raw_handle() as isize);
                    }
                    let ast = ap.stdout.take();
                    (aj, Arc::new(Mutex::new(Some(ap))), ast)
                }
                Err(_) => (None, Arc::new(Mutex::new(None)), None),
            }
        } else {
            (None, Arc::new(Mutex::new(None)), None)
        };

        let stop_v = Arc::clone(&stop);
        let fin_v = Arc::clone(&finished);
        let frame_slot = Arc::clone(&latest_frame);
        let total_dur = timeline.total_duration();
        let video_thread = Some(std::thread::spawn(move || {
            if let Some(mut stdout) = v_stdout {
                let mut buf = vec![0u8; frame_bytes];
                let mut frame_idx: u64 = 0;
                loop {
                    if stop_v.load(Ordering::Acquire) {
                        break;
                    }
                    if stdout.read_exact(&mut buf).is_err() {
                        break;
                    }
                    if stop_v.load(Ordering::Acquire) {
                        break;
                    }
                    let target_elapsed = frame_idx as f64 / PREVIEW_FPS as f64;
                    let actual_elapsed = start_clock.elapsed().as_secs_f64();
                    if target_elapsed > actual_elapsed + 0.002 {
                        let wait = (target_elapsed - actual_elapsed).min(0.25);
                        std::thread::sleep(Duration::from_secs_f64(wait));
                    } else if actual_elapsed > target_elapsed + 0.12 {
                        // Drop late frame so playback stays synced with audio clock.
                        frame_idx += 1;
                        continue;
                    }
                    let t_pos = (start_t + target_elapsed).clamp(0.0, total_dur);
                    *lock_unpoison(&frame_slot) = Some(DecodedFrame {
                        timeline_pos: t_pos,
                        width: out_w,
                        height: out_h,
                        rgba: buf.clone(),
                    });
                    frame_idx += 1;
                }
            }
            fin_v.store(true, Ordering::Release);
        }));

        let audio_thread = a_stdout.map(|mut ast| {
            let stop_a = Arc::clone(&stop);
            std::thread::spawn(move || {
                #[cfg(windows)]
                {
                    let Some(mut out) = winmm_audio::WinmmAudioOut::open() else {
                        let mut sink = [0u8; 4096];
                        while !stop_a.load(Ordering::Acquire) {
                            match ast.read(&mut sink) {
                                Ok(0) | Err(_) => break,
                                Ok(_) => {}
                            }
                        }
                        return;
                    };
                    let mut buf = vec![0u8; winmm_audio::CHUNK_BYTES];
                    while !stop_a.load(Ordering::Acquire) {
                        match ast.read(&mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => out.write_chunk(&buf[..n], &stop_a),
                        }
                    }
                    if !stop_a.load(Ordering::Acquire) {
                        out.drain(&stop_a);
                    }
                }
                #[cfg(not(windows))]
                {
                    let _ = (ast, stop_a);
                }
            })
        });

        self.session = Some(SessionHandles {
            stop,
            finished,
            latest_frame,
            video_job: v_job,
            audio_job,
            video_child,
            audio_child,
            video_thread,
            audio_thread,
        });
        Ok(())
    }

    /// Returns `(latest_decoded_frame, reached_end)`.
    pub fn poll_frame(&mut self) -> (Option<DecodedFrame>, bool) {
        let Some(ref s) = self.session else {
            return (None, false);
        };
        let frame = lock_unpoison(&s.latest_frame).take();
        let ended = s.finished.load(Ordering::Acquire);
        if ended {
            self.stop();
        }
        (frame, ended)
    }

    pub fn stop(&mut self) {
        let Some(mut s) = self.session.take() else {
            return;
        };
        s.stop.store(true, Ordering::Release);
        if let Some(mut c) = lock_unpoison(&s.video_child).take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        if let Some(mut c) = lock_unpoison(&s.audio_child).take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        // Drop job objects to guarantee any child decoder process is terminated immediately.
        drop(s.video_job.take());
        drop(s.audio_job.take());
        if let Some(th) = s.video_thread.take() {
            let _ = th.join();
        }
        if let Some(th) = s.audio_thread.take() {
            let _ = th.join();
        }
    }
}

impl Drop for VideoPlayer {
    fn drop(&mut self) {
        self.stop();
    }
}
