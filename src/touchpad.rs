//! Live Precision Touchpad finger-contact tracking.
//!
//! On Windows, `winit` receives touchpad scrolling through `WM_MOUSEHWHEEL`,
//! which never signals when fingers lift off the pad. Watching Precision
//! Touchpad HID reports (`UsagePage = 0x0D`, `Usage = 0x05`) via Win32 Raw
//! Input gives the live number of touching fingers so an interactive two-finger
//! swipe stays alive as long as both fingers remain on the pad and finishes the
//! instant they lift.
//!
//! On macOS and Linux, `winit` already reports `TouchPhase::Start`/`End`, so
//! `active_contacts()` returns `None` and the gesture relies on those phases.

#[cfg(test)]
use std::cell::Cell;

#[cfg(test)]
thread_local! {
    static TEST_CONTACTS: Cell<Option<u32>> = const { Cell::new(None) };
}

/// Overrides the reported touchpad contact count for the current test thread.
#[cfg(test)]
pub fn override_contacts(contacts: Option<u32>) {
    TEST_CONTACTS.with(|cell| cell.set(contacts));
}

/// Starts the platform touchpad contact listener (once per process on Windows)
/// and registers `ctx` so lifting fingers wakes the UI immediately.
pub fn ensure_started(ctx: &egui::Context) {
    #[cfg(all(windows, not(test)))]
    imp::ensure_started(ctx);
    #[cfg(not(all(windows, not(test))))]
    let _ = ctx;
}

/// Returns the live number of fingers touching a Precision Touchpad, when the
/// platform provides an active HID contact stream.
pub fn active_contacts() -> Option<u32> {
    #[cfg(test)]
    if let Some(contacts) = TEST_CONTACTS.with(Cell::get) {
        return Some(contacts);
    }
    #[cfg(all(windows, not(test)))]
    {
        imp::active_contacts()
    }
    #[cfg(not(all(windows, not(test))))]
    {
        None
    }
}

#[cfg(all(windows, not(test)))]
mod imp {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Mutex, Once};

    use windows::Win32::Devices::HumanInterfaceDevice::{
        HID_USAGE_DIGITIZER_TOUCH_PAD, HID_USAGE_PAGE_DIGITIZER, HIDP_CAPS, HIDP_STATUS_SUCCESS,
        HidP_GetCaps, HidP_GetUsageValue, HidP_GetUsages, HidP_Input, PHIDP_PREPARSED_DATA,
    };
    use windows::Win32::Foundation::{HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::UI::Input::{
        GetRawInputData, GetRawInputDeviceInfoW, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE,
        RAWINPUTHEADER, RID_INPUT, RIDEV_INPUTSINK, RIDI_PREPARSEDDATA, RIM_TYPEHID,
        RegisterRawInputDevices,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, HWND_MESSAGE, MSG,
        RegisterClassExW, WINDOW_EX_STYLE, WINDOW_STYLE, WM_INPUT, WNDCLASSEXW,
    };
    use windows::core::PCWSTR;

    /// HID Digitizer Usage: Tip Switch (1 while finger touches pad, 0 on lift).
    const HID_USAGE_DIGITIZER_TIP_SWITCH: u16 = 0x42;
    /// HID Digitizer Usage: Contact Count (contacts described in this frame).
    const HID_USAGE_DIGITIZER_CONTACT_COUNT: u16 = 0x54;

    static START: Once = Once::new();
    static SEEN: AtomicBool = AtomicBool::new(false);
    static CONTACTS: AtomicU32 = AtomicU32::new(0);
    static REPAINT_CTX: Mutex<Option<egui::Context>> = Mutex::new(None);

    struct DeviceState {
        preparsed: Vec<u8>,
        link_collections: u16,
        expected: u32,
        seen_slots: u32,
        frame_tips: u32,
    }

    thread_local! {
        static RAW_BUF: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
        static DEVICES: RefCell<HashMap<isize, DeviceState>> = RefCell::new(HashMap::new());
    }

    pub(super) fn ensure_started(ctx: &egui::Context) {
        if let Ok(mut guard) = REPAINT_CTX.lock() {
            *guard = Some(ctx.clone());
        }
        START.call_once(|| {
            let _ = std::thread::Builder::new()
                .name("zapfast-touchpad".into())
                .spawn(run_listener);
        });
    }

    pub(super) fn active_contacts() -> Option<u32> {
        SEEN.load(Ordering::Acquire)
            .then(|| CONTACTS.load(Ordering::Acquire))
    }

    fn publish_contacts(count: u32) {
        let prev = CONTACTS.swap(count, Ordering::AcqRel);
        SEEN.store(true, Ordering::Release);
        if prev >= 2 && count < 2 {
            if let Ok(guard) = REPAINT_CTX.lock()
                && let Some(ctx) = guard.as_ref()
            {
                ctx.request_repaint();
            }
        }
    }

    fn run_listener() {
        let class_name: Vec<u16> = "ZapFastTouchpadWatcher\0".encode_utf16().collect();
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wnd_proc),
            hInstance: HINSTANCE::default(),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        // SAFETY: `wc` is a valid WNDCLASSEXW whose class name stays alive
        // for the duration of this thread.
        unsafe {
            if RegisterClassExW(&wc) == 0 {
                return;
            }
            let Ok(hwnd) = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(class_name.as_ptr()),
                PCWSTR::null(),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            ) else {
                return;
            };
            let device = RAWINPUTDEVICE {
                usUsagePage: HID_USAGE_PAGE_DIGITIZER,
                usUsage: HID_USAGE_DIGITIZER_TOUCH_PAD,
                dwFlags: RIDEV_INPUTSINK,
                hwndTarget: hwnd,
            };
            if RegisterRawInputDevices(&[device], std::mem::size_of::<RAWINPUTDEVICE>() as u32)
                .is_err()
            {
                return;
            }
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = DispatchMessageW(&msg);
            }
        }
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_INPUT {
            handle_raw_input(HRAWINPUT(lparam.0 as *mut core::ffi::c_void));
            return LRESULT(0);
        }
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    fn handle_raw_input(handle: HRAWINPUT) {
        let header_size = std::mem::size_of::<RAWINPUTHEADER>() as u32;
        let mut size = 0u32;
        // SAFETY: Querying required buffer size with `pdata = None`.
        let status = unsafe { GetRawInputData(handle, RID_INPUT, None, &mut size, header_size) };
        if status == u32::MAX || size < header_size {
            return;
        }
        RAW_BUF.with(|buf_cell| {
            let mut buf = buf_cell.borrow_mut();
            if buf.len() < size as usize {
                buf.resize(size as usize, 0);
            }
            let mut written = size;
            // SAFETY: `buf` has at least `size` bytes.
            let copied = unsafe {
                GetRawInputData(
                    handle,
                    RID_INPUT,
                    Some(buf.as_mut_ptr().cast()),
                    &mut written,
                    header_size,
                )
            };
            if copied == u32::MAX || (copied as usize) < std::mem::size_of::<RAWINPUTHEADER>() {
                return;
            }
            // SAFETY: `RAWINPUTHEADER` is at the start of `buf`.
            let header = unsafe { std::ptr::read_unaligned(buf.as_ptr().cast::<RAWINPUTHEADER>()) };
            if header.dwType != RIM_TYPEHID.0 {
                return;
            }
            let hid_offset = std::mem::offset_of!(RAWINPUT, data);
            let raw_data_offset = hid_offset + 8; // dwSizeHid (4) + dwCount (4)
            if (copied as usize) < raw_data_offset {
                return;
            }
            let dw_size_hid = u32::from_ne_bytes([
                buf[hid_offset],
                buf[hid_offset + 1],
                buf[hid_offset + 2],
                buf[hid_offset + 3],
            ]) as usize;
            let dw_count = u32::from_ne_bytes([
                buf[hid_offset + 4],
                buf[hid_offset + 5],
                buf[hid_offset + 6],
                buf[hid_offset + 7],
            ]) as usize;
            if dw_size_hid == 0 || dw_count == 0 {
                return;
            }
            let total_hid = dw_size_hid.saturating_mul(dw_count);
            if raw_data_offset.saturating_add(total_hid) > copied as usize {
                return;
            }
            let mut report_buf = vec![0u8; dw_size_hid];
            DEVICES.with(|devices_cell| {
                let mut devices = devices_cell.borrow_mut();
                let key = header.hDevice.0 as isize;
                let state = match devices.entry(key) {
                    std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        let Some(loaded) = load_device(header.hDevice) else {
                            return;
                        };
                        entry.insert(loaded)
                    }
                };
                for idx in 0..dw_count {
                    let start = raw_data_offset + idx * dw_size_hid;
                    report_buf.copy_from_slice(&buf[start..start + dw_size_hid]);
                    process_report(state, &mut report_buf);
                }
            });
        });
    }

    fn load_device(device: HANDLE) -> Option<DeviceState> {
        let mut size = 0u32;
        // SAFETY: Querying preparsed data byte length for `device`.
        let status =
            unsafe { GetRawInputDeviceInfoW(Some(device), RIDI_PREPARSEDDATA, None, &mut size) };
        if status == u32::MAX || size == 0 {
            return None;
        }
        let mut preparsed = vec![0u8; size as usize];
        let copied = unsafe {
            GetRawInputDeviceInfoW(
                Some(device),
                RIDI_PREPARSEDDATA,
                Some(preparsed.as_mut_ptr().cast()),
                &mut size,
            )
        };
        if copied == u32::MAX {
            return None;
        }
        let mut caps = HIDP_CAPS::default();
        let pp = PHIDP_PREPARSED_DATA(preparsed.as_mut_ptr() as isize);
        let caps_status = unsafe { HidP_GetCaps(pp, &mut caps) };
        if caps_status != HIDP_STATUS_SUCCESS {
            return None;
        }
        Some(DeviceState {
            preparsed,
            link_collections: caps.NumberLinkCollectionNodes,
            expected: 0,
            seen_slots: 0,
            frame_tips: 0,
        })
    }

    fn process_report(state: &mut DeviceState, report: &mut [u8]) {
        let pp = PHIDP_PREPARSED_DATA(state.preparsed.as_mut_ptr() as isize);
        let mut contact_count = 0u32;
        let has_contact_count = unsafe {
            HidP_GetUsageValue(
                HidP_Input,
                HID_USAGE_PAGE_DIGITIZER,
                None,
                HID_USAGE_DIGITIZER_CONTACT_COUNT,
                &mut contact_count,
                pp,
                report,
            ) == HIDP_STATUS_SUCCESS
        };

        let mut tips_in_packet = 0u32;
        let mut valid_collections = 0u32;
        let mut usages = [0u16; 16];
        for lc in 1..state.link_collections {
            let mut len = usages.len() as u32;
            let status = unsafe {
                HidP_GetUsages(
                    HidP_Input,
                    HID_USAGE_PAGE_DIGITIZER,
                    Some(lc),
                    usages.as_mut_ptr(),
                    &mut len,
                    pp,
                    report,
                )
            };
            if status == HIDP_STATUS_SUCCESS {
                valid_collections += 1;
                if usages[..len as usize].contains(&HID_USAGE_DIGITIZER_TIP_SWITCH) {
                    tips_in_packet += 1;
                }
            }
        }

        let slots = valid_collections.max(1);
        if !has_contact_count {
            publish_contacts(tips_in_packet);
            return;
        }

        if contact_count > 0 {
            if contact_count <= slots {
                // Parallel mode: every contact in the frame is in this packet.
                state.expected = 0;
                state.seen_slots = 0;
                state.frame_tips = 0;
                publish_contacts(tips_in_packet);
            } else {
                // Hybrid multi-packet mode: first packet of a frame.
                state.expected = contact_count;
                state.seen_slots = slots;
                state.frame_tips = tips_in_packet;
            }
        } else if state.expected > 0 {
            // Hybrid continuation packet.
            state.seen_slots += slots;
            state.frame_tips += tips_in_packet;
            if state.seen_slots >= state.expected {
                let total = state.frame_tips;
                state.expected = 0;
                state.seen_slots = 0;
                state.frame_tips = 0;
                publish_contacts(total);
            }
        } else {
            publish_contacts(tips_in_packet);
        }
    }
}
