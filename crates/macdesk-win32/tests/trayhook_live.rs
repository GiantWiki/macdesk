//! Live end-to-end check for the optional explorer tray hook.
//!
//! Ignored by default because it needs a live Windows Explorer taskbar session and
//! triggers a `TaskbarCreated` broadcast. Run manually with:
//!
//!   $env:MACDESK_TRAYHOOK_DLL = "<repo>\crates\macdesk-trayhook\target\release\macdesk_trayhook.dll"
//!   cargo test -p macdesk-win32 --test trayhook_live -- --ignored --nocapture

use macdesk_core::state::TrayAppItem;
use macdesk_win32::trayhook;
use std::time::{Duration, Instant};

#[test]
#[ignore = "needs a live Windows Explorer session; run explicitly with --ignored"]
fn live_hook_enriches_items_from_real_explorer() {
    // The hook is installed lazily and only observes packets arriving afterwards;
    // the host broadcasts TaskbarCreated ~500ms after installing to make running
    // apps re-register. Poll for up to 10s for at least one record.
    let deadline = Instant::now() + Duration::from_secs(10);
    let records = loop {
        let recs = trayhook::snapshot();
        if !recs.is_empty() {
            break recs;
        }
        if Instant::now() >= deadline {
            panic!("no tray hook records captured within 10s (is Explorer running?)");
        }
        std::thread::sleep(Duration::from_millis(250));
    };

    println!("captured {} records", records.len());
    for r in records.iter().take(8) {
        println!(
            "  hwnd={:#x} pid={} uid={} cb={:#x} uver={}",
            r.hwnd, r.pid, r.uid, r.callback_msg, r.u_version
        );
    }
    let with_cb = records.iter().filter(|r| r.callback_msg != 0).count();
    assert!(with_cb > 0, "expected at least one record with a callback message");

    // Enrich a registry-style item: callback_msg == 0, pid from the hook record.
    let r = records
        .iter()
        .find(|r| r.callback_msg != 0)
        .expect("record with callback");
    let mut items = vec![TrayAppItem {
        pid: r.pid,
        uid: r.uid,
        callback_msg: 0,
        ..Default::default()
    }];
    trayhook::apply_to_items(&mut items);
    assert_eq!(items[0].callback_msg, r.callback_msg);
    assert_eq!(items[0].hwnd, r.hwnd as isize);
    assert_eq!(items[0].uid, r.uid);
    assert_eq!(items[0].u_version, r.u_version);

    // Click-time enrich on a stale item must also resolve.
    let mut stale = TrayAppItem {
        pid: 0,
        uid: 0,
        exe_path: String::new(),
        ..Default::default()
    };
    trayhook::enrich_item(&mut stale);
    // No exe/pid info: may stay unresolved, but must not panic.
    let _ = stale.callback_msg;
}
