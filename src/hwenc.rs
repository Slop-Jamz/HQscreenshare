//! GPU video encoding through Windows Media Foundation. Uses the hardware encoders
//! that ship with the graphics driver (NVIDIA NVENC, AMD AMF, Intel Quick Sync),
//! so nothing extra has to be installed. Encoded frames are handed to a callback;
//! the room forwards them to libwebrtc's pass-through (pre-encoded) video source.
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Once, OnceLock};
use std::time::Duration;
use windows::Win32::Foundation::VARIANT_TRUE;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows::Win32::System::Variant::{VARIANT, VT_BOOL, VT_UI4};
use windows::core::{GUID, Interface, PWSTR};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GpuCodec { H264, Av1 }

impl GpuCodec {
    /// Value stored in settings / passed through `Mode::Host { codec }`.
    pub fn setting(self) -> &'static str { match self { GpuCodec::H264 => "gpu/H264", GpuCodec::Av1 => "gpu/AV1" } }
    pub fn from_setting(s: &str) -> Option<GpuCodec> {
        match s { "gpu/H264" => Some(GpuCodec::H264), "gpu/AV1" => Some(GpuCodec::Av1), _ => None }
    }
    /// RTP mime type WebRTC negotiates for this codec.
    pub fn mime(self) -> &'static str { match self { GpuCodec::H264 => "video/H264", GpuCodec::Av1 => "video/AV1" } }
    fn subtype(self) -> GUID { match self { GpuCodec::H264 => MFVideoFormat_H264, GpuCodec::Av1 => MFVideoFormat_AV1 } }
}

/// One encoded access unit.
pub struct Encoded<'a> {
    pub data: &'a [u8],
    pub timestamp_us: i64,
    pub key: bool,
    pub width: u32,
    pub height: u32,
}

type OnFrame = Box<dyn Fn(Encoded<'_>) + Send + Sync>;

fn mf_init() {
    // Every thread that touches MF objects joins the multithreaded apartment.
    // (Fails harmlessly if the thread already chose an apartment.)
    unsafe { let _ = CoInitializeEx(None, COINIT_MULTITHREADED); }
    static START: Once = Once::new();
    START.call_once(|| unsafe { let _ = MFStartup(MF_VERSION, MFSTARTUP_FULL); });
}

struct Found { act: IMFActivate, name: String, vendor: String }

fn vendor_rank(v: &str) -> u8 {
    let v = v.to_uppercase();
    if v.contains("10DE") { 0 } else if v.contains("1002") { 1 } else if v.contains("8086") { 2 } else { 3 }
}

fn enumerate(codec: GpuCodec) -> Vec<Found> {
    mf_init();
    let mut out = Vec::new();
    unsafe {
        let info = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: codec.subtype() };
        let mut acts: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut n = 0u32;
        if MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER, None, Some(&info), &mut acts, &mut n).is_err() || acts.is_null() {
            return out;
        }
        for i in 0..n as usize {
            if let Some(act) = std::ptr::read(acts.add(i)) {
                let s = |key: &GUID| -> String {
                    let mut p = PWSTR::null(); let mut len = 0u32;
                    if act.GetAllocatedString(key, &mut p, &mut len).is_ok() {
                        let r = p.to_string().unwrap_or_default();
                        CoTaskMemFree(Some(p.0 as _));
                        r
                    } else { String::new() }
                };
                let name = s(&MFT_FRIENDLY_NAME_Attribute);
                let vendor = s(&MFT_ENUM_HARDWARE_VENDOR_ID_Attribute);
                out.push(Found { act, name, vendor });
            }
        }
        CoTaskMemFree(Some(acts as _));
    }
    out.sort_by_key(|f| vendor_rank(&f.vendor));
    out
}

/// Name of the hardware encoder that would be used for `codec`, if any (cached).
pub fn available(codec: GpuCodec) -> Option<String> {
    static CACHE: OnceLock<Mutex<std::collections::HashMap<GpuCodec, Option<String>>>> = OnceLock::new();
    let m = CACHE.get_or_init(Default::default);
    if let Some(v) = m.lock().unwrap().get(&codec) { return v.clone(); }
    let v = enumerate(codec).into_iter().next().map(|f| pretty_name(&f));
    m.lock().unwrap().insert(codec, v.clone());
    v
}

fn pretty_name(f: &Found) -> String {
    let brand = match vendor_rank(&f.vendor) { 0 => "NVIDIA", 1 => "AMD", 2 => "Intel", _ => "" };
    if f.name.to_uppercase().contains(&brand.to_uppercase()) || brand.is_empty() { f.name.clone() } else { format!("{brand} {}", f.name) }
}

fn var_u32(v: u32) -> VARIANT {
    let mut x = VARIANT::default();
    unsafe { let i = &mut *x.Anonymous.Anonymous; i.vt = VT_UI4; i.Anonymous.ulVal = v; }
    x
}
fn var_true() -> VARIANT {
    let mut x = VARIANT::default();
    unsafe { let i = &mut *x.Anonymous.Anonymous; i.vt = VT_BOOL; i.Anonymous.boolVal = VARIANT_TRUE; }
    x
}

struct Inner {
    mft: IMFTransform,
    api: Option<ICodecAPI>,
    in_id: u32,
    out_id: u32,
    is_async: bool,
    provides_samples: bool,
    out_size: u32,
    /// Input slots the async MFT has asked for (METransformNeedInput).
    slots: Mutex<u32>,
    slot_ready: Condvar,
    failed: AtomicBool,
    codec: GpuCodec,
    width: u32,
    height: u32,
    fps: u32,
    seq_header: Mutex<Vec<u8>>,
    on_frame: OnFrame,
    frames_out: AtomicU64,
}
// The MFT is free-threaded (async MFTs must be); we serialise what needs it.
unsafe impl Send for Inner {}
unsafe impl Sync for Inner {}

pub struct HwEncoder {
    inner: Arc<Inner>,
    act: IMFActivate,
    done: Option<std::sync::mpsc::Receiver<()>>,
    pub name: String,
}
unsafe impl Send for HwEncoder {}

impl HwEncoder {
    /// Opens the best hardware encoder for `codec` at the given size.
    pub fn new(codec: GpuCodec, width: u32, height: u32, fps: u32, bitrate: u32, on_frame: OnFrame) -> anyhow::Result<HwEncoder> {
        let mut on_frame = Some(on_frame);
        let mut errs = Vec::new();
        for f in enumerate(codec) {
            match unsafe { Self::open(&f, codec, width, height, fps, bitrate, &mut on_frame) } {
                Ok(e) => return Ok(e),
                Err(e) => {
                    errs.push(format!("{}: {e}", f.name));
                    unsafe { let _ = f.act.ShutdownObject(); }
                    if on_frame.is_none() { break; }
                }
            }
        }
        if errs.is_empty() { anyhow::bail!("no hardware {codec:?} encoder on this PC") }
        anyhow::bail!("GPU encoder failed to start ({})", errs.join("; "))
    }

    unsafe fn open(f: &Found, codec: GpuCodec, w: u32, h: u32, fps: u32, bitrate: u32, on_frame: &mut Option<OnFrame>) -> anyhow::Result<HwEncoder> { unsafe {
        let mft: IMFTransform = f.act.ActivateObject()?;
        let attrs = mft.GetAttributes()?;
        let is_async = attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0;
        if is_async { attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?; }
        let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
        let (mut ins, mut outs) = ([0u32], [0u32]);
        if mft.GetStreamIDs(&mut ins, &mut outs).is_err() { ins = [0]; outs = [0]; }
        let (in_id, out_id) = (ins[0], outs[0]);

        let api: Option<ICodecAPI> = mft.cast().ok();
        if let Some(a) = &api {
            // Real-time settings; each is best-effort (drivers differ in what they accept).
            let _ = a.SetValue(&CODECAPI_AVLowLatencyMode, &var_true());
            let _ = a.SetValue(&CODECAPI_AVEncCommonRateControlMode, &var_u32(eAVEncCommonRateControlMode_CBR.0 as u32));
            let _ = a.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &var_u32(bitrate));
            let _ = a.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &var_u32(0));
            let _ = a.SetValue(&CODECAPI_AVEncMPVGOPSize, &var_u32(fps.max(1) * 10));
            // Fastest preset: with a mostly still desktop the GPU sits at idle clocks,
            // where slower presets can't finish a 3440x1440 frame within 16.7 ms.
            let _ = a.SetValue(&CODECAPI_AVEncCommonQualityVsSpeed, &var_u32(0));
        }

        let size = ((w as u64) << 32) | h as u64;
        let rate = ((fps.max(1) as u64) << 32) | 1;
        let ot = MFCreateMediaType()?;
        ot.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        ot.SetGUID(&MF_MT_SUBTYPE, &codec.subtype())?;
        ot.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
        ot.SetUINT64(&MF_MT_FRAME_SIZE, size)?;
        ot.SetUINT64(&MF_MT_FRAME_RATE, rate)?;
        ot.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        ot.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
        if codec == GpuCodec::H264 { ot.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?; }
        mft.SetOutputType(out_id, &ot, 0)?;

        let it = MFCreateMediaType()?;
        it.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        it.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        it.SetUINT64(&MF_MT_FRAME_SIZE, size)?;
        it.SetUINT64(&MF_MT_FRAME_RATE, rate)?;
        it.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        it.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
        mft.SetInputType(in_id, &it, 0)?;

        let info = mft.GetOutputStreamInfo(out_id)?;
        let provides_samples = info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32) != 0;

        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;

        let inner = Arc::new(Inner {
            mft: mft.clone(), api, in_id, out_id, is_async, provides_samples,
            out_size: info.cbSize.max(w * h * 2), slots: Mutex::new(0), slot_ready: Condvar::new(), failed: AtomicBool::new(false),
            codec, width: w, height: h, fps: fps.max(1), seq_header: Mutex::new(Vec::new()),
            on_frame: on_frame.take().unwrap(), frames_out: AtomicU64::new(0),
        });
        let mut done = None;
        if is_async {
            let gen_: IMFMediaEventGenerator = mft.cast()?;
            let gen_ = SendBox(gen_);
            let inner2 = inner.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            done = Some(rx);
            std::thread::Builder::new().name("gpu-encoder".into()).spawn(move || {
                mf_init();
                let g = gen_;
                loop {
                    let ev = match g.0.GetEvent(MF_EVENT_FLAG_NONE) { Ok(e) => e, Err(_) => break };
                    let t = ev.GetType().unwrap_or(0);
                    if t == METransformNeedInput.0 as u32 {
                        *inner2.slots.lock().unwrap() += 1;
                        inner2.slot_ready.notify_one();
                    } else if t == METransformHaveOutput.0 as u32 {
                        if let Err(e) = inner2.pull_output() {
                            crate::room::trace(&format!("gpu encoder output error: {e}"));
                            inner2.failed.store(true, Ordering::Relaxed);
                            break;
                        }
                    } else if t == METransformDrainComplete.0 as u32 {
                        break;
                    } else if t == MEError.0 as u32 {
                        crate::room::trace(&format!("gpu encoder error event {:?}", ev.GetStatus()));
                        inner2.failed.store(true, Ordering::Relaxed);
                        break;
                    }
                }
                let _ = tx.send(());
            })?;
        }
        Ok(HwEncoder { inner, act: f.act.clone(), done, name: pretty_name(f) })
    }}

    pub fn width(&self) -> u32 { self.inner.width }
    pub fn height(&self) -> u32 { self.inner.height }
    pub fn fps(&self) -> u32 { self.inner.fps }
    pub fn failed(&self) -> bool { self.inner.failed.load(Ordering::Relaxed) }
    pub fn frames_out(&self) -> u64 { self.inner.frames_out.load(Ordering::Relaxed) }

    pub fn set_bitrate(&self, bps: u32) {
        if let Some(a) = &self.inner.api { unsafe { let _ = a.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &var_u32(bps)); } }
    }

    /// Feeds one NV12 frame (tightly packed, width × height). Returns false if the
    /// encoder wasn't ready for input (frame skipped) or has failed.
    pub fn encode(&self, nv12: &[u8], timestamp_us: i64, keyframe: bool) -> bool {
        let i = &self.inner;
        if i.failed.load(Ordering::Relaxed) { return false; }
        if i.is_async {
            // Drivers often take one frame at a time; wait up to one frame for it.
            let wait = Duration::from_micros(1_000_000 / i.fps as u64);
            let mut s = i.slot_ready.wait_timeout_while(i.slots.lock().unwrap(), wait, |n| *n == 0).unwrap().0;
            if *s == 0 { return false; }
            *s -= 1;
        }
        let r = unsafe { self.feed(nv12, timestamp_us, keyframe) };
        match r {
            Ok(()) => true,
            Err(e) => {
                crate::room::trace(&format!("gpu encoder input error: {e}"));
                i.failed.store(true, Ordering::Relaxed);
                false
            }
        }
    }

    unsafe fn feed(&self, nv12: &[u8], ts_us: i64, keyframe: bool) -> windows::core::Result<()> { unsafe {
        let i = &self.inner;
        if keyframe {
            if let Some(a) = &i.api { let _ = a.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &var_u32(1)); }
        }
        let buf = MFCreateMemoryBuffer(nv12.len() as u32)?;
        let mut p: *mut u8 = std::ptr::null_mut();
        buf.Lock(&mut p, None, None)?;
        std::ptr::copy_nonoverlapping(nv12.as_ptr(), p, nv12.len());
        buf.Unlock()?;
        buf.SetCurrentLength(nv12.len() as u32)?;
        let s = MFCreateSample()?;
        s.AddBuffer(&buf)?;
        s.SetSampleTime(ts_us * 10)?;
        s.SetSampleDuration(10_000_000 / i.fps as i64)?;
        i.mft.ProcessInput(i.in_id, &s, 0)?;
        if !i.is_async {
            loop {
                match i.pull_output() {
                    Ok(true) => continue,
                    Ok(false) => break,
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(())
    }}
}

struct SendBox<T>(T);
unsafe impl<T> Send for SendBox<T> {}

impl Inner {
    /// Pulls one output sample. Ok(false) when the encoder has nothing yet.
    fn pull_output(&self) -> windows::core::Result<bool> { unsafe {
        let sample = if self.provides_samples { None } else {
            let s = MFCreateSample()?;
            s.AddBuffer(&MFCreateMemoryBuffer(self.out_size)?)?;
            Some(s)
        };
        let mut db = [MFT_OUTPUT_DATA_BUFFER { dwStreamID: self.out_id, pSample: ManuallyDrop::new(sample), dwStatus: 0, pEvents: ManuallyDrop::new(None) }];
        let mut status = 0u32;
        let r = self.mft.ProcessOutput(0, &mut db, &mut status);
        let sample = ManuallyDrop::take(&mut db[0].pSample);
        drop(ManuallyDrop::take(&mut db[0].pEvents));
        if let Err(e) = r {
            if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT { return Ok(false); }
            if e.code() == MF_E_TRANSFORM_STREAM_CHANGE {
                let t = self.mft.GetOutputAvailableType(self.out_id, 0)?;
                self.mft.SetOutputType(self.out_id, &t, 0)?;
                return Ok(true);
            }
            return Err(e);
        }
        let Some(sample) = sample else { return Ok(false) };
        self.deliver(&sample)?;
        Ok(true)
    }}

    fn deliver(&self, sample: &IMFSample) -> windows::core::Result<()> { unsafe {
        let ts_us = sample.GetSampleTime().unwrap_or(0) / 10;
        let mut key = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
        let mb = sample.ConvertToContiguousBuffer()?;
        let mut p: *mut u8 = std::ptr::null_mut();
        let mut len = 0u32;
        mb.Lock(&mut p, None, Some(&mut len))?;
        let mut data = std::slice::from_raw_parts(p, len as usize).to_vec();
        mb.Unlock()?;
        if data.is_empty() { return Ok(()); }
        if self.codec == GpuCodec::H264 {
            let nals = h264_nal_types(&data);
            key |= nals.contains(&5);
            if nals.contains(&7) {
                // Keep the parameter sets for keyframes that arrive without them.
                *self.seq_header.lock().unwrap() = h264_param_sets(&data);
            } else if key {
                let mut hdr = self.seq_header.lock().unwrap().clone();
                if hdr.is_empty() {
                    if let Ok(t) = self.mft.GetOutputCurrentType(self.out_id) {
                        if let Ok(n) = t.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) {
                            hdr = vec![0u8; n as usize];
                            if t.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut hdr, None).is_err() { hdr.clear(); }
                        }
                    }
                }
                if !hdr.is_empty() { hdr.extend_from_slice(&data); data = hdr; }
            }
        }
        self.frames_out.fetch_add(1, Ordering::Relaxed);
        (self.on_frame)(Encoded { data: &data, timestamp_us: ts_us, key, width: self.width, height: self.height });
        Ok(())
    }}
}

/// Byte ranges of Annex-B NAL units (payload after the start code).
fn h264_nals(d: &[u8]) -> Vec<(usize, usize)> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= d.len() {
        if d[i] == 0 && d[i + 1] == 0 && d[i + 2] == 1 { starts.push((i, i + 3)); i += 3; } else { i += 1; }
    }
    let mut out = Vec::new();
    for (k, &(_, payload)) in starts.iter().enumerate() {
        let mut end = starts.get(k + 1).map(|s| s.0).unwrap_or(d.len());
        if k + 1 < starts.len() && end > payload && d[end - 1] == 0 { end -= 1; }
        out.push((payload, end));
    }
    out
}
fn h264_nal_types(d: &[u8]) -> Vec<u8> { h264_nals(d).into_iter().filter(|r| r.0 < d.len()).map(|r| d[r.0] & 0x1f).collect() }
fn h264_param_sets(d: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for (s, e) in h264_nals(d) {
        if s < d.len() && matches!(d[s] & 0x1f, 7 | 8) { out.extend_from_slice(&[0, 0, 0, 1]); out.extend_from_slice(&d[s..e]); }
    }
    out
}

impl Drop for HwEncoder {
    fn drop(&mut self) {
        unsafe {
            let m = &self.inner.mft;
            let _ = m.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = m.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
            if let Some(rx) = self.done.take() { let _ = rx.recv_timeout(Duration::from_secs(2)); }
            let _ = m.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            let _ = self.act.ShutdownObject();
        }
    }
}
