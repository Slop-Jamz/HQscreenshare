//! HDR support for capture: finds out whether a display is in HDR mode, and turns
//! HDR pictures into normal (SDR) ones on the graphics card.
//!
//! In HDR mode Windows composes in "scRGB": linear light where 1.0 is 80 nits and
//! highlights go far above that. Normal white sits at the display's "SDR content
//! brightness". We divide by that white, so ordinary windows and text come out
//! as on an SDR display, and only compress when brighter things are visible.
use std::time::Instant;
use windows::Win32::Devices::Display::*;
use windows::Win32::Foundation::{ERROR_SUCCESS, HWND, POINT};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Gdi::*;
use windows::core::{PCSTR, PCWSTR, Result, s};

/// The display a window is (mostly) on.
pub fn window_monitor(hwnd: isize) -> HMONITOR {
    unsafe { MonitorFromWindow(HWND(hwnd as _), MONITOR_DEFAULTTONEAREST) }
}

/// The display behind a libwebrtc screen id (an index into Windows' display devices).
pub fn screen_monitor(id: u64) -> Option<HMONITOR> {
    unsafe {
        let mut d = DISPLAY_DEVICEW { cb: size_of::<DISPLAY_DEVICEW>() as u32, ..Default::default() };
        EnumDisplayDevicesW(PCWSTR::null(), id as u32, &mut d, 0).ok().ok()?;
        let mut m = DEVMODEW { dmSize: size_of::<DEVMODEW>() as u16, ..Default::default() };
        EnumDisplaySettingsW(PCWSTR(d.DeviceName.as_ptr()), ENUM_CURRENT_SETTINGS, &mut m).ok().ok()?;
        let p = m.Anonymous1.Anonymous2.dmPosition;
        let mon = MonitorFromPoint(POINT { x: p.x, y: p.y }, MONITOR_DEFAULTTONULL);
        (!mon.is_invalid()).then_some(mon)
    }
}

/// DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO_2 (Windows 11 24H2), missing from the bindings.
#[repr(C)]
#[derive(Default)]
struct ColorInfo2 { header: DISPLAYCONFIG_DEVICE_INFO_HEADER, value: u32, encoding: u32, bits: u32, active_mode: u32 }

/// How bright normal white is on this display, in nits, if it is in HDR mode.
pub fn sdr_white(mon: HMONITOR) -> Option<f32> {
    unsafe {
        let mut mi = MONITORINFOEXW::default();
        mi.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        GetMonitorInfoW(mon, &mut mi as *mut _ as *mut MONITORINFO).ok().ok()?;
        let (mut np, mut nm) = (0u32, 0u32);
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm) != ERROR_SUCCESS { return None; }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
        if QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, &mut np, paths.as_mut_ptr(), &mut nm, modes.as_mut_ptr(), None) != ERROR_SUCCESS { return None; }
        for p in &paths[..np as usize] {
            let mut name = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
            name.header = header::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>(DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, p.sourceInfo.adapterId, p.sourceInfo.id);
            if DisplayConfigGetDeviceInfo(&mut name.header) != 0 || name.viewGdiDeviceName != mi.szDevice { continue; }
            let t = &p.targetInfo;
            let mut c2 = ColorInfo2 { header: header::<ColorInfo2>(DISPLAYCONFIG_DEVICE_INFO_TYPE(15), t.adapterId, t.id), ..Default::default() };
            let hdr = if DisplayConfigGetDeviceInfo(&mut c2.header) == 0 { c2.active_mode == 2 } else {
                let mut c = DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO::default();
                c.header = header::<DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO>(DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO, t.adapterId, t.id);
                // enabled, and not merely "wide colour enforced"
                DisplayConfigGetDeviceInfo(&mut c.header) == 0 && c.Anonymous.value & 0b110 == 0b010
            };
            if !hdr { return None; }
            let mut w = DISPLAYCONFIG_SDR_WHITE_LEVEL::default();
            w.header = header::<DISPLAYCONFIG_SDR_WHITE_LEVEL>(DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL, t.adapterId, t.id);
            let ok = DisplayConfigGetDeviceInfo(&mut w.header) == 0 && w.SDRWhiteLevel > 0;
            return Some(if ok { w.SDRWhiteLevel as f32 * 80.0 / 1000.0 } else { 200.0 });
        }
        None
    }
}

fn header<T>(kind: DISPLAYCONFIG_DEVICE_INFO_TYPE, adapter: windows::Win32::Foundation::LUID, id: u32) -> DISPLAYCONFIG_DEVICE_INFO_HEADER {
    DISPLAYCONFIG_DEVICE_INFO_HEADER { r#type: kind, size: size_of::<T>() as u32, adapterId: adapter, id }
}

const SHADER: &str = r"
cbuffer C : register(b0) { float scale; float peak; float2 size; };
Texture2D<float4> src : register(t0);

float4 vs(uint i : SV_VertexID) : SV_Position { return float4(i == 1 ? 3 : -1, i == 2 ? -3 : 1, 0, 1); }

float brightest(float3 c) { return max(c.r, max(c.g, c.b)); }

// 1.0 = normal white. Straight through while nothing on screen is brighter than
// that; otherwise everything above KNEE is bent so that `peak` lands on 1.0.
// Scaling all three channels alike keeps bright colours from turning white.
static const float KNEE = 0.6;
float4 tone(float4 p : SV_Position) : SV_Target {
    float3 c = max(src.Load(int3(p.xy, 0)).rgb * scale, 0);
    float m = brightest(c);
    if (m > KNEE) {
        float d = (min(m, peak) - KNEE) / (1 - KNEE), top = (peak - KNEE) / (1 - KNEE);
        c *= (KNEE + (1 - KNEE) * d * (1 + d / (top * top)) / (1 + d)) / m;
    }
    c = saturate(c);
    c = c <= 0.0031308 ? c * 12.92 : 1.055 * pow(c, 1 / 2.4) - 0.055;
    return float4(c, 1);
}

// Brightest of 8x8 samples in each cell of a coarse grid.
float stat(float4 p : SV_Position) : SV_Target {
    float2 cell = size / float2(64, 36), at = floor(p.xy) * cell;
    float m = 0;
    for (uint i = 0; i < 64; i++)
        m = max(m, brightest(src.Load(int3(at + (float2(i % 8, i / 8) + 0.5) / 8 * cell, 0)).rgb));
    return m * scale;
}";

const GRID: (u32, u32) = (64, 36);

pub struct ToneMapper {
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    vs: ID3D11VertexShader,
    tone: ID3D11PixelShader,
    stat: ID3D11PixelShader,
    cb: ID3D11Buffer,
    out: Option<(ID3D11Texture2D, ID3D11RenderTargetView, u32, u32)>,
    grid: (ID3D11Texture2D, ID3D11RenderTargetView, ID3D11Texture2D),
    /// Smoothed brightness of the picture's highlights (1 = normal white).
    peak: f32,
    last: Option<Instant>,
}

impl ToneMapper {
    pub fn new(device: &ID3D11Device, ctx: &ID3D11DeviceContext) -> Result<ToneMapper> {
        unsafe {
            let (vb, tb, sb) = (compile(s!("vs"), s!("vs_5_0"))?, compile(s!("tone"), s!("ps_5_0"))?, compile(s!("stat"), s!("ps_5_0"))?);
            let (mut vs, mut tone, mut stat, mut cb) = (None, None, None, None);
            device.CreateVertexShader(bytes(&vb), None, Some(&mut vs))?;
            device.CreatePixelShader(bytes(&tb), None, Some(&mut tone))?;
            device.CreatePixelShader(bytes(&sb), None, Some(&mut stat))?;
            let bd = D3D11_BUFFER_DESC { ByteWidth: 16, Usage: D3D11_USAGE_DEFAULT, BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32, ..Default::default() };
            device.CreateBuffer(&bd, None, Some(&mut cb))?;
            let (gt, gv) = target(device, GRID.0, GRID.1, DXGI_FORMAT_R32_FLOAT)?;
            let gs = texture(device, GRID.0, GRID.1, DXGI_FORMAT_R32_FLOAT, D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_READ.0 as u32)?;
            Ok(ToneMapper { device: device.clone(), ctx: ctx.clone(), vs: vs.unwrap(), tone: tone.unwrap(), stat: stat.unwrap(), cb: cb.unwrap(),
                out: None, grid: (gt, gv, gs), peak: 1.0, last: None })
        }
    }

    /// Converts the top-left `w`×`h` of `src`. `white` is normal white in nits and
    /// `gain` the host's brightness choice. Returns the SDR picture and whether the
    /// brightness adaptation is still moving (so a still picture needs another pass).
    pub fn run(&mut self, src: &ID3D11Texture2D, w: u32, h: u32, white: f32, gain: f32) -> Result<(ID3D11Texture2D, bool)> {
        unsafe {
            if self.out.as_ref().is_none_or(|o| (o.2, o.3) != (w, h)) {
                let (t, v) = target(&self.device, w, h, DXGI_FORMAT_B8G8R8A8_UNORM)?;
                self.out = Some((t, v, w, h));
            }
            let mut srv = None;
            self.device.CreateShaderResourceView(src, None, Some(&mut srv))?;
            let scale = 80.0 / white * gain;

            self.draw(&srv, &self.stat, &self.grid.1, GRID, [scale, 1.0, w as f32, h as f32]);
            self.ctx.CopyResource(&self.grid.2, &self.grid.0);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx.Map(&self.grid.2, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
            let mut v = Vec::with_capacity((GRID.0 * GRID.1) as usize);
            for y in 0..GRID.1 {
                let row = (m.pData as *const u8).add((y * m.RowPitch) as usize) as *const f32;
                v.extend_from_slice(std::slice::from_raw_parts(row, GRID.0 as usize));
            }
            self.ctx.Unmap(&self.grid.2, 0);
            // Ignore the brightest 0.5 % so one glint doesn't dim the whole picture.
            let at = v.len() - 1 - v.len() / 200;
            let bright = *v.select_nth_unstable_by(at, f32::total_cmp).1;
            let goal = if bright.is_finite() && bright > 1.02 { bright } else { 1.0 };
            self.peak = match self.last {
                None => goal,
                // Follow brighter scenes quickly and darker ones slowly, like an eye would.
                Some(t) => {
                    let tau = if goal > self.peak { 0.12 } else { 0.6 };
                    self.peak + (goal - self.peak) * (1.0 - (-t.elapsed().as_secs_f32() / tau).exp())
                }
            };
            self.last = Some(Instant::now());
            let moving = (self.peak - goal).abs() > 0.004 * goal;
            if !moving { self.peak = goal; }

            let o = self.out.as_ref().unwrap();
            self.draw(&srv, &self.tone, &o.1, (w, h), [scale, self.peak, w as f32, h as f32]);
            Ok((o.0.clone(), moving))
        }
    }

    unsafe fn draw(&self, srv: &Option<ID3D11ShaderResourceView>, ps: &ID3D11PixelShader, to: &ID3D11RenderTargetView, size: (u32, u32), consts: [f32; 4]) {
        unsafe {
            let c = &self.ctx;
            c.UpdateSubresource(&self.cb, 0, None, consts.as_ptr() as _, 0, 0);
            c.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            c.VSSetShader(&self.vs, None);
            c.PSSetShader(ps, None);
            c.PSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            c.PSSetShaderResources(0, Some(&[srv.clone()]));
            c.RSSetViewports(Some(&[D3D11_VIEWPORT { TopLeftX: 0.0, TopLeftY: 0.0, Width: size.0 as f32, Height: size.1 as f32, MinDepth: 0.0, MaxDepth: 1.0 }]));
            c.OMSetRenderTargets(Some(&[Some(to.clone())]), None);
            c.Draw(3, 0);
            c.ClearState();
        }
    }
}

fn compile(entry: PCSTR, model: PCSTR) -> Result<ID3DBlob> {
    let mut code = None;
    unsafe { D3DCompile(SHADER.as_ptr() as _, SHADER.len(), PCSTR::null(), None, None, entry, model, 0, 0, &mut code, None)?; }
    Ok(code.unwrap())
}

unsafe fn bytes(b: &ID3DBlob) -> &[u8] { unsafe { std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()) } }

pub fn texture(device: &ID3D11Device, w: u32, h: u32, format: DXGI_FORMAT, usage: D3D11_USAGE, bind: u32, cpu: u32) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w, Height: h, MipLevels: 1, ArraySize: 1, Format: format, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: usage, BindFlags: bind, CPUAccessFlags: cpu, MiscFlags: 0,
    };
    let mut t = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut t))?; }
    Ok(t.unwrap())
}

fn target(device: &ID3D11Device, w: u32, h: u32, format: DXGI_FORMAT) -> Result<(ID3D11Texture2D, ID3D11RenderTargetView)> {
    let t = texture(device, w, h, format, D3D11_USAGE_DEFAULT, D3D11_BIND_RENDER_TARGET.0 as u32, 0)?;
    let mut v = None;
    unsafe { device.CreateRenderTargetView(&t, None, Some(&mut v))?; }
    Ok((t, v.unwrap()))
}
