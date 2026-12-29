//! Shows a small HDR window with patches of known brightness for a few seconds and
//! prints what the capture code turns them into. Needs a display in HDR mode.
#![allow(dead_code)]
#[path = "../src/hdr.rs"]
mod hdr;
#[path = "../src/wgc.rs"]
mod wgc;
use std::time::{Duration, Instant};
use wgc::{Grabber, Hdr, Target};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Interface, w};

unsafe extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT { unsafe { DefWindowProcW(h, m, w, l) } }

#[link(name = "user32")]
unsafe extern "system" { fn SetProcessDPIAware() -> i32; }

const N: usize = 8;
const W: i32 = 800;
const H: i32 = 300;

fn main() { unsafe { run().unwrap() } }

unsafe fn run() -> windows::core::Result<()> {
    unsafe {
        let _ = SetProcessDPIAware();
        let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), lpszClassName: w!("HQSSHdr"), ..Default::default() };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(WS_EX_NOACTIVATE | WS_EX_TOPMOST | WS_EX_TOOLWINDOW, w!("HQSSHdr"), w!("HQSS HDR check"), WS_POPUP, 100, 100, W, H, None, None, None, None)?;
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let mon = hdr::window_monitor(hwnd.0 as isize);
        let t = Instant::now();
        let white = hdr::sdr_white(mon);
        println!("SDR white {white:?} nits, looked up in {:.2} ms; screen 0 is the same display: {}", t.elapsed().as_secs_f64() * 1e3, hdr::screen_monitor(0) == Some(mon));
        let Some(white) = white else { println!("display is not in HDR mode"); return Ok(()) };
        let u = white / 80.0;
        // colours in units of normal white
        let patches: [(&str, [f32; 3]); N] = [
            ("black", [0.0; 3]), ("sRGB 128 grey", [0.2158605; 3]), ("SDR white", [1.0; 3]), ("SDR orange 230,120,20", [0.7912979, 0.1878208, 0.0069954]),
            ("2x white", [2.0; 3]), ("4x white", [4.0; 3]), ("4x orange", [4.0, 1.0, 0.1]), ("SDR 200 grey", [0.5775804; 3]),
        ];
        let (mut dev, mut ctx) = (None, None);
        D3D11CreateDevice(None, D3D_DRIVER_TYPE_HARDWARE, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut dev), None, Some(&mut ctx))?;
        let (dev, ctx): (ID3D11Device, ID3D11DeviceContext) = (dev.unwrap(), ctx.unwrap());
        let fac: IDXGIFactory2 = dev.cast::<IDXGIDevice>()?.GetAdapter()?.GetParent()?;
        let sd = DXGI_SWAP_CHAIN_DESC1 { Width: W as u32, Height: H as u32, Format: DXGI_FORMAT_R16G16B16A16_FLOAT, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT, BufferCount: 2, SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD, ..Default::default() };
        let sc = fac.CreateSwapChainForHwnd(&dev, hwnd, &sd, None, None)?;
        sc.cast::<IDXGISwapChain3>()?.SetColorSpace1(DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709)?;
        let ctx1: ID3D11DeviceContext1 = ctx.cast()?;
        let draw = |shown: usize| -> windows::core::Result<()> {
            let bb: ID3D11Texture2D = sc.GetBuffer(0)?;
            let mut rtv = None;
            dev.CreateRenderTargetView(&bb, None, Some(&mut rtv))?;
            let rtv = rtv.unwrap();
            for (i, (_, c)) in patches.iter().enumerate() {
                let c = if i < shown { *c } else { [0.0; 3] };
                let x = i as i32 * W / N as i32;
                ctx1.ClearView(&rtv, &[c[0] * u, c[1] * u, c[2] * u, 1.0], Some(&[RECT { left: x, top: 0, right: x + W / N as i32, bottom: H }]));
            }
            sc.Present(1, DXGI_PRESENT(0)).ok()
        };
        let pump = || { let mut m = MSG::default(); while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() { DispatchMessageW(&m); } };
        let hdr = Some(Hdr { white, gain: 1.0 });
        let win = Target::Window(hwnd.0 as isize);
        for (what, target, mode, shown, ox) in [
            ("window, SDR colours only", win, hdr, 4, 0), ("window, with highlights", win, hdr, N, 0),
            ("window, conversion off", win, None, N, 0), ("window, 50 % brightness", win, Some(Hdr { white, gain: 0.5 }), N, 0),
            ("whole screen, HDR", Target::Screen(mon), hdr, N, 100),
        ] {
            println!("\n{what}:");
            let mut g = Grabber::new(target, mode)?;
            let (mut seen, mut ms, mut fresh, mut n) = (vec![[0u8; 3]; N], 0.0, 0, 0);
            let t0 = Instant::now();
            while t0.elapsed() < Duration::from_millis(3000) {
                pump();
                draw(shown)?; // waits for the next refresh
                let t = Instant::now();
                fresh += g.grab(|d, stride, w, _| if w as i32 >= W {
                    for (i, s) in seen.iter_mut().enumerate() {
                        let (x, y) = (ox + i * W as usize / N + 50, ox + 150);
                        let o = y * stride as usize + x * 4;
                        *s = [d[o + 2], d[o + 1], d[o]];
                    }
                })? as u32;
                ms += t.elapsed().as_secs_f64() * 1e3; n += 1;
            }
            for (i, (name, _)) in patches.iter().enumerate().take(shown) { println!("  {name:24} -> {:?}", seen[i]); }
            println!("  {:.2} ms per grab, {} new pictures in {n} grabs", ms / n as f64, fresh);
        }
        Ok(())
    }
}
