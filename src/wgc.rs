//! Capture through Windows.Graphics.Capture: the desktop compositor hands over each
//! finished frame as a GPU texture, so it is fast and works for games. Used for
//! windows (libwebrtc's own window capturer needs ~23 ms per 1080p frame) and for
//! screens in HDR mode, where frames are taken in full range and toned down to SDR.
use crate::hdr::{ToneMapper, texture};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HMODULE, HWND};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::{IsIconic, IsWindow};
use windows::core::{Interface, Result, factory};

#[derive(Clone, Copy, PartialEq)]
pub enum Target { Window(isize), Screen(HMONITOR) }

/// How to turn HDR into SDR.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Hdr {
    /// Brightness of normal white on the captured display, in nits.
    pub white: f32,
    /// The host's brightness choice (1 = as is).
    pub gain: f32,
}

pub struct Grabber {
    target: Target,
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    rt_device: IDirect3DDevice,
    _item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    pool_size: SizeInt32,
    /// CPU-readable copy of the latest frame, and its size.
    staging: Option<(ID3D11Texture2D, u32, u32)>,
    closed: Arc<AtomicBool>,
    hdr: Option<Hdr>,
    mapper: Option<ToneMapper>,
    /// The latest HDR frame, kept to redo a still picture when brightness changes.
    held: Option<Direct3D11CaptureFrame>,
    redo: bool,
    /// Since when the latest frame has been missing part of a window that grew, or was skipped.
    cropped: Option<Instant>,
}

fn format(hdr: Option<Hdr>) -> DirectXPixelFormat {
    if hdr.is_some() { DirectXPixelFormat::R16G16B16A16Float } else { DirectXPixelFormat::B8G8R8A8UIntNormalized }
}
/// HDR keeps one frame checked out, so it needs one more to stay smooth.
fn buffers(hdr: Option<Hdr>) -> i32 { if hdr.is_some() { 3 } else { 2 } }

impl Grabber {
    pub fn new(target: Target, hdr: Option<Hdr>) -> Result<Grabber> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
            let item: GraphicsCaptureItem = match target {
                Target::Window(h) => interop.CreateForWindow(HWND(h as _))?,
                Target::Screen(m) => interop.CreateForMonitor(m)?,
            };
            let (mut device, mut ctx) = (None, None);
            D3D11CreateDevice(None, D3D_DRIVER_TYPE_HARDWARE, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT, None,
                D3D11_SDK_VERSION, Some(&mut device), None, Some(&mut ctx))?;
            let (device, ctx): (ID3D11Device, ID3D11DeviceContext) = (device.unwrap(), ctx.unwrap());
            let mapper = if hdr.is_some() { Some(ToneMapper::new(&device, &ctx)?) } else { None };
            let rt_device: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&device.cast::<IDXGIDevice>()?)?.cast()?;
            let pool_size = at_least_one(item.Size()?);
            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&rt_device, format(hdr), buffers(hdr), pool_size)?;
            let session = pool.CreateCaptureSession(&item)?;
            let _ = session.SetIsCursorCaptureEnabled(true);
            let _ = session.SetIsBorderRequired(false); // Windows 11; older versions show a yellow outline
            let closed = Arc::new(AtomicBool::new(false));
            let c = closed.clone();
            item.Closed(&TypedEventHandler::new(move |_, _| { c.store(true, Ordering::Relaxed); Ok(()) }))?;
            session.StartCapture()?;
            Ok(Grabber { target, device, ctx, rt_device, _item: item, pool, session, pool_size, staging: None, closed, hdr, mapper, held: None, redo: false, cropped: None })
        }
    }

    /// The window no longer exists, or the display was disconnected.
    pub fn closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed) || matches!(self.target, Target::Window(h) if !unsafe { IsWindow(Some(HWND(h as _))) }.as_bool())
    }

    /// Changes the brightness of a running HDR conversion. Turning it on or off needs a
    /// new Grabber: a still window sends no new frame when only the format changes.
    pub fn set_hdr(&mut self, hdr: Hdr) {
        if self.hdr.is_some() { self.hdr = Some(hdr); self.redo = true; }
    }

    fn minimized(&self) -> bool { matches!(self.target, Target::Window(h) if unsafe { IsIconic(HWND(h as _)) }.as_bool()) }

    fn release_held(&mut self) { if let Some(f) = self.held.take() { let _ = f.Close(); } }

    /// Calls `f(bgra, stride, width, height)` with the current picture. A window or
    /// screen that hasn't redrawn (or is minimized) gives its last picture again.
    /// Returns whether the picture is new.
    pub fn grab(&mut self, f: impl FnOnce(&[u8], u32, u32, u32)) -> Result<bool> {
        let mut newest: Option<Direct3D11CaptureFrame> = None;
        while let Ok(fr) = self.pool.TryGetNextFrame() {
            if let Some(old) = newest.replace(fr) { let _ = old.Close(); }
        }
        let fresh = newest.is_some();
        // A still window that grew may never send its full picture to the resized pool,
        // but a new capture always starts with one.
        if !fresh && self.cropped.is_some_and(|t| t.elapsed() > Duration::from_millis(200)) && !self.minimized() {
            *self = Grabber::new(self.target, self.hdr)?;
            return Ok(false);
        }
        if let Some(fr) = newest {
            self.release_held();
            let r = self.copy(&fr);
            let size = at_least_one(fr.ContentSize()?);
            if self.hdr.is_some() { self.held = Some(fr); } else { let _ = fr.Close(); }
            r?;
            if size != self.pool_size {
                self.release_held();
                self.pool.Recreate(&self.rt_device, format(self.hdr), buffers(self.hdr), size)?;
                self.pool_size = size;
            }
        } else if self.redo && let Some(fr) = self.held.clone() {
            self.copy(&fr)?;
        }
        unsafe {
            let Some((tex, w, h)) = &self.staging else {
                self.device.GetDeviceRemovedReason()?;
                return Ok(false);
            };
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx.Map(tex, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
            f(std::slice::from_raw_parts(m.pData as *const u8, (m.RowPitch * h) as usize), m.RowPitch, *w, *h);
            self.ctx.Unmap(tex, 0);
        }
        Ok(fresh)
    }

    fn copy(&mut self, fr: &Direct3D11CaptureFrame) -> Result<()> {
        unsafe {
            let tex: ID3D11Texture2D = fr.Surface()?.cast::<IDirect3DDxgiInterfaceAccess>()?.GetInterface()?;
            let mut d = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut d);
            // Mid-resize the texture and the content differ in size: take what both cover.
            let c = fr.ContentSize()?;
            let (w, h) = ((c.Width.max(0) as u32).min(d.Width) & !1, (c.Height.max(0) as u32).min(d.Height) & !1);
            // Minimized windows can report a tiny stand-in: keep the last real picture.
            // Once it is back, a still window may not send this one again.
            if w < 2 || h < 2 || self.minimized() { self.cropped = Some(Instant::now()); return Ok(()); }
            self.cropped = (c.Width as u32 > d.Width || c.Height as u32 > d.Height).then(Instant::now);
            self.redo = false;
            let tex = match (self.hdr, &mut self.mapper) {
                (Some(hdr), Some(mapper)) if d.Format == DXGI_FORMAT_R16G16B16A16_FLOAT => {
                    let (t, moving) = mapper.run(&tex, w, h, hdr.white, hdr.gain)?;
                    self.redo = moving;
                    t
                }
                _ if d.Format == DXGI_FORMAT_B8G8R8A8_UNORM => tex,
                _ => return Ok(()), // left over from before a switch
            };
            if self.staging.as_ref().is_none_or(|s| (s.1, s.2) != (w, h)) {
                let t = texture(&self.device, w, h, DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_READ.0 as u32)?;
                self.staging = Some((t, w, h));
            }
            let b = D3D11_BOX { left: 0, top: 0, front: 0, right: w, bottom: h, back: 1 };
            self.ctx.CopySubresourceRegion(&self.staging.as_ref().unwrap().0, 0, 0, 0, 0, &tex, 0, Some(&b));
            Ok(())
        }
    }
}

fn at_least_one(s: SizeInt32) -> SizeInt32 { SizeInt32 { Width: s.Width.max(1), Height: s.Height.max(1) } }

impl Drop for Grabber {
    fn drop(&mut self) {
        self.release_held();
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}
