//! Measure the Dock's foreground snapshot path. Only timings and sizes leave memory.
//! Change of focus ends the run rather than mixing unrelated window sizes in the results.
use macdesk_win32::window_preview::capture_snapshot_timed;
use std::time::{Duration, Instant};
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

fn main() -> anyhow::Result<()> {
    let window = unsafe { GetForegroundWindow() };
    anyhow::ensure!(!window.is_invalid(), "No visible foreground window");
    println!("sample,capture_us,width,height,conversion_us");
    for index in 0..35 {
        if unsafe { GetForegroundWindow() } != window {
            eprintln!("Focus changed; ending this sample series");
            break;
        }
        let start = Instant::now();
        let mut conversion = 0;
        let frame = capture_snapshot_timed(window.0 as isize, &mut conversion);
        let elapsed = start.elapsed().as_micros();
        let (width, height) = frame.map(|bmp| (bmp.width, bmp.height)).unwrap_or_default();
        println!("{index},{elapsed},{width},{height},{conversion}");
        std::thread::sleep(Duration::from_millis(350).saturating_sub(start.elapsed()));
    }
    Ok(())
}
