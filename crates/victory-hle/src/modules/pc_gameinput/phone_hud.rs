//! Recognizes the active phone screen from its visible HUD prompts.

use super::mnk::{PhonePage, contextual_phone_wheel, direct_app_detection};
use std::mem::size_of;
use std::ptr::{null_mut, NonNull};
use std::sync::OnceLock;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::time::{Duration, Instant};
use windows::Globalization::Language;
use windows::Graphics::Imaging::{BitmapAlphaMode, BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Storage::Streams::DataWriter;
use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};
use windows::core::HSTRING;
use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    ClientToScreen, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC,
    SelectObject, SetStretchBltMode, StretchBlt, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS,
    HALFTONE, SRCCOPY,
};
use windows_sys::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetClientRect, GetForegroundWindow};

const WIDTH: i32 = 480;
const HEIGHT: i32 = 270;
const PIXEL_BYTES: usize = (WIDTH * HEIGHT * 4) as usize;
// At the normalized HUD scale the right-hand keycaps begin around x=397.
// Keeping the original scale avoids changing the rasterization of the text.
const LABEL_WIDTH: i32 = 391;
const SAMPLE_INTERVAL: Duration = Duration::from_millis(140);
const MAX_AGE: Duration = Duration::from_millis(520);

#[derive(Clone, Copy)]
struct Request {
    window: usize,
    at: Instant,
}

impl Request {
    fn belongs_to(self, window: usize, opened: Instant) -> bool {
        self.window == window && self.at >= opened
    }
}

struct Observation {
    request: Request,
    sampled: Instant,
    evidence: Option<PageEvidence>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PageEvidence {
    Home,
    App,
    PossibleHome,
    Unclassified,
}

impl PageEvidence {
    fn page(self) -> Option<PhonePage> {
        match self {
            Self::Home => Some(PhonePage::Home),
            Self::App => Some(PhonePage::App),
            Self::PossibleHome | Self::Unclassified => None,
        }
    }
}

struct Worker {
    send: SyncSender<Request>,
    receive: Receiver<Observation>,
}

impl Worker {
    fn start() -> Option<Self> {
        let (send, requests) = mpsc::sync_channel::<Request>(1);
        let (results, receive) = mpsc::sync_channel(1);
        std::thread::Builder::new().name("phone-hud".into()).spawn(move || {
            // SAFETY: initialize WinRT on this worker and balance it at exit.
            if unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.is_err() {
                return;
            }
            let engine = Language::CreateLanguage(&HSTRING::from("zh-Hans-CN"))
                .and_then(|language| OcrEngine::TryCreateFromLanguage(&language));
            if let Ok(engine) = engine {
                let mut pixels = vec![0; PIXEL_BYTES];
                let mut labels = vec![0; (LABEL_WIDTH * HEIGHT * 4) as usize];
                while let Ok(request) = requests.recv() {
                    let sampled = Instant::now();
                    let evidence = if sampled.saturating_duration_since(request.at) < MAX_AGE
                        && capture(request.window as HWND, &mut pixels)
                    {
                        recognize(&engine, &pixels, &mut labels)
                    } else {
                        None
                    };
                    let _ = results.try_send(Observation { request, sampled, evidence });
                }
            }
            // SAFETY: this thread successfully initialized WinRT above.
            unsafe { RoUninitialize() };
        }).ok()?;
        Some(Self { send, receive })
    }
}

#[derive(Default)]
struct PageTracker {
    latest: Option<(PhonePage, Instant)>,
    possible_app: bool,
}

impl PageTracker {
    fn observe(&mut self, page: PhonePage, at: Instant) {
        // Moving between home tiles can briefly obscure one of the three prompts.
        if page == PhonePage::App
            && !self.possible_app
            && self.latest.is_some_and(|(old, seen)| {
                old == PhonePage::Home && at.saturating_duration_since(seen) < MAX_AGE
            })
        {
            self.possible_app = true;
            return;
        }
        self.latest = Some((page, at));
        self.possible_app = false;
    }

    fn current(&self, opened: Instant, now: Instant) -> (PhonePage, bool) {
        if let Some((page, _)) = self.latest.filter(|&(_, at)| now.duration_since(at) < MAX_AGE) {
            (page, self.possible_app)
        } else {
            (PhonePage::App, self.latest.is_none() && now.duration_since(opened) < MAX_AGE)
        }
    }
}

#[derive(Default)]
struct ConfirmedPage {
    latest: Option<(PhonePage, Instant)>,
    visible: bool,
    // Confirm/Back can leave the previous screen visible for another frame.
    // Seeing the same page again may also be genuine (e.g. nested App menus).
    before_change: Option<PhonePage>,
    same_since: Option<Instant>,
    unclassified_since: Option<Instant>,
    home_hint: Option<Instant>,
    inferred_app: bool,
}

impl ConfirmedPage {
    fn begin_change(&mut self) {
        self.before_change = self.latest.take().map(|(page, _)| page).or(self.before_change);
        self.same_since = None;
        self.visible = false;
        self.unclassified_since = None;
        self.inferred_app = false;
    }

    fn observe_capture(&mut self, evidence: Option<PageEvidence>, at: Instant, direct: bool) {
        if direct {
            match evidence {
                Some(PageEvidence::PossibleHome) => {
                    self.home_hint = Some(at);
                    self.unclassified_since = None;
                    self.inferred_app = false;
                }
                Some(PageEvidence::Unclassified) if self.before_change.is_none()
                    && self.home_hint.is_none_or(|hint| at.saturating_duration_since(hint) >= MAX_AGE)
                    && (self.latest.is_none() || self.inferred_app) =>
                {
                    // The game reports an open phone. A direct App may have
                    // no prompts in the HUD crop. Give the Home prompts time
                    // to appear before releasing the first queued notch.
                    let since = self.unclassified_since.get_or_insert(at);
                    let elapsed = at.saturating_duration_since(*since);
                    if !self.inferred_app && elapsed >= MAX_AGE {
                        *since = at;
                    } else if self.inferred_app || elapsed >= SAMPLE_INTERVAL {
                        self.observe(Some(PhonePage::App), at);
                        self.inferred_app = true;
                        return;
                    }
                }
                _ => {
                    self.unclassified_since = None;
                    if evidence.and_then(PageEvidence::page).is_some() {
                        self.inferred_app = false;
                        self.home_hint = None;
                    }
                }
            }
        }
        self.observe(evidence.and_then(PageEvidence::page), at);
    }

    fn observe(&mut self, page: Option<PhonePage>, at: Instant) {
        let Some(page) = page else {
            self.visible = false;
            self.same_since = None;
            return;
        };
        if self.before_change == Some(page) {
            let since = *self.same_since.get_or_insert(at);
            let age = at.saturating_duration_since(since);
            if age >= MAX_AGE {
                self.same_since = Some(at);
                return;
            }
            if age < SAMPLE_INTERVAL {
                return;
            }
        }
        self.before_change = None;
        self.same_since = None;
        self.latest = Some((page, at));
        self.visible = true;
    }

    fn page(&self, now: Instant) -> Option<PhonePage> {
        self.latest
            .filter(|&(_, at)| self.visible && now.saturating_duration_since(at) < MAX_AGE)
            .map(|(page, _)| page)
    }
}

#[derive(Default)]
pub(super) struct PhoneHud {
    worker: OnceLock<Option<Worker>>,
    opened: Option<Instant>,
    last_request: Option<Instant>,
    in_flight: bool,
    tracker: PageTracker,
    confirmed: ConfirmedPage,
    reported: Option<PhonePage>,
}

impl PhoneHud {
    /// The title's phone-open flag is sufficient to start sampling immediately.
    /// Within an open phone, allow its input to reach the game before capturing.
    pub(super) fn invalidate(&mut self) {
        let settling = if self.opened.is_some() { SAMPLE_INTERVAL / 2 } else { Duration::ZERO };
        self.opened = Some(Instant::now() + settling);
        self.last_request = None;
        self.confirmed.begin_change();
        self.reported = None;
    }

    /// Returns the current page and whether to wait before starting a new wheel pulse.
    pub(super) fn page(&mut self, window: Option<HWND>) -> (Option<PhonePage>, bool) {
        let Some(window) = window else {
            self.opened = None;
            self.last_request = None;
            self.tracker = PageTracker::default();
            self.confirmed = ConfirmedPage::default();
            self.reported = None;
            return (None, false);
        };
        let contextual = contextual_phone_wheel();
        static ENABLED: OnceLock<bool> = OnceLock::new();
        if !*ENABLED.get_or_init(|| std::env::var_os("VICTORY_PHONE_HUD").is_some_and(|v| v == "1")) {
            return (None, false);
        }

        let Some(worker) = self.worker.get_or_init(Worker::start).as_ref() else {
            return if contextual { (None, true) } else { (Some(PhonePage::App), false) };
        };
        let now = Instant::now();
        let opened = *self.opened.get_or_insert(now);
        if let Ok(result) = worker.receive.try_recv() {
            self.in_flight = false;
            if result.request.belongs_to(window as usize, opened) && now.saturating_duration_since(result.sampled) < MAX_AGE {
                if contextual {
                    self.confirmed.observe_capture(result.evidence, result.sampled, direct_app_detection());
                } else if let Some(page) = result.evidence.and_then(PageEvidence::page) {
                    self.tracker.observe(page, result.sampled);
                }
            }
        }

        if now < opened {
            return (None, true);
        }
        if !self.in_flight && self.last_request.is_none_or(|at| now.duration_since(at) >= SAMPLE_INTERVAL)
            && worker.send.try_send(Request { window: window as usize, at: now }).is_ok() {
            self.in_flight = true;
            self.last_request = Some(now);
        }
        if contextual {
            let page = self.confirmed.page(now);
            if let Some(page) = page && self.reported != Some(page) {
                tracing::info!(?page, sampling_ms = now.saturating_duration_since(opened).as_millis() as u64,
                    "phone HUD page ready");
                self.reported = Some(page);
            }
            return (page, page.is_none());
        }
        let (page, waiting) = self.tracker.current(opened, now);
        (Some(page), waiting)
    }
}

fn classify(text: &str, contextual: bool, direct: bool) -> PageEvidence {
    let compact: String = text.chars().filter(|ch| !ch.is_whitespace()).collect();
    let reminders = compact.contains("提醒事项");
    let select = compact.contains("选择");
    let exit = compact.contains("退出");
    let back = compact.contains("返回");
    let app_action = compact.contains("滚动") || compact.contains("查看评论") || compact.contains("标签页");
    if reminders && select && exit && (!contextual || !back) {
        PageEvidence::Home
    } else if !contextual
        || back && !reminders && !exit && (select || app_action)
        || direct && (app_action || back && !(reminders && select && exit))
    {
        PageEvidence::App
    } else if reminders || select && exit {
        PageEvidence::PossibleHome
    } else {
        PageEvidence::Unclassified
    }
}

fn copy_labels(pixels: &[u8], labels: &mut [u8]) {
    let label_stride = LABEL_WIDTH as usize * 4;
    for (row, out) in pixels.chunks_exact(WIDTH as usize * 4).zip(labels.chunks_exact_mut(label_stride)) {
        out.copy_from_slice(&row[..label_stride]);
    }
}

fn recognize(engine: &OcrEngine, pixels: &[u8], labels: &mut [u8]) -> Option<PageEvidence> {
    let contextual = contextual_phone_wheel();
    let direct = contextual && direct_app_detection();
    let mut cropped = None;
    if contextual {
        copy_labels(pixels, labels);
        cropped = recognize_region(engine, labels, LABEL_WIDTH, true, direct);
        if cropped.and_then(PageEvidence::page).is_some() {
            return cropped;
        }
    }
    // A different HUD scale can put words outside the narrow region. Each
    // pass must independently satisfy the page signature on this same frame.
    let full = recognize_region(engine, pixels, WIDTH, contextual, direct)?;
    if full == PageEvidence::Unclassified && cropped == Some(PageEvidence::PossibleHome) {
        return cropped;
    }
    Some(full)
}

fn recognize_region(engine: &OcrEngine, pixels: &[u8], width: i32, contextual: bool, direct: bool) -> Option<PageEvidence> {
    let writer = DataWriter::new().ok()?;
    writer.WriteBytes(pixels).ok()?;
    let buffer = writer.DetachBuffer().ok()?;
    let bitmap = SoftwareBitmap::CreateCopyWithAlphaFromBuffer(
        &buffer, BitmapPixelFormat::Bgra8, width, HEIGHT, BitmapAlphaMode::Ignore,
    ).ok()?;
    let result = engine.RecognizeAsync(&bitmap).ok()?.join().ok()?;
    Some(classify(&result.Text().ok()?.to_string_lossy(), contextual, direct))
}

fn capture(window: HWND, pixels: &mut [u8]) -> bool {
    // SAFETY: all Win32 handles are used on this worker. The DIB has exactly
    // WIDTH*HEIGHT 32-bit pixels and remains alive until after the copy.
    unsafe {
        if GetForegroundWindow() != window {
            return false;
        }
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let mut rect = RECT::default();
        let mut origin = POINT::default();
        if GetClientRect(window, &mut rect) == 0 || ClientToScreen(window, &mut origin) == 0 {
            return false;
        }
        let source_height = rect.bottom / 5;
        let source_width = rect.bottom * 36 / 100;
        if source_height < 72 || source_width > rect.right {
            return false;
        }
        let screen = GetDC(null_mut());
        if screen.is_null() {
            return false;
        }
        let captured = blit(screen, origin, rect, source_width, source_height, pixels);
        ReleaseDC(null_mut(), screen);
        captured && GetForegroundWindow() == window
    }
}

unsafe fn blit(
    screen: windows_sys::Win32::Graphics::Gdi::HDC, origin: POINT, rect: RECT,
    width: i32, height: i32, pixels: &mut [u8],
) -> bool {
    // SAFETY: caller supplies a valid screen DC and an exactly sized destination.
    unsafe {
        let dc = CreateCompatibleDC(screen);
        if dc.is_null() {
            return false;
        }
        let bitmap = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: WIDTH,
                biHeight: -HEIGHT,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = null_mut();
        let dib = CreateDIBSection(dc, &bitmap, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        let mut copied = false;
        if !dib.is_null() {
            let previous = SelectObject(dc, dib);
            if !previous.is_null() && let Some(bits) = NonNull::new(bits.cast::<u8>()) {
                SetStretchBltMode(dc, HALFTONE);
                if StretchBlt(dc, 0, 0, WIDTH, HEIGHT, screen, origin.x + rect.right - width,
                    origin.y + rect.bottom - height, width, height, SRCCOPY) != 0
                {
                    windows_sys::Win32::Graphics::Gdi::GdiFlush();
                    pixels.copy_from_slice(std::slice::from_raw_parts(bits.as_ptr(), PIXEL_BYTES));
                    copied = true;
                }
                SelectObject(dc, previous);
            }
            DeleteObject(dib);
        }
        DeleteDC(dc);
        copied
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_crop_keeps_every_text_row_at_the_original_scale() {
        let mut pixels = vec![0; PIXEL_BYTES];
        let mut labels = vec![0; (LABEL_WIDTH * HEIGHT * 4) as usize];
        for (y, row) in pixels.chunks_exact_mut(WIDTH as usize * 4).enumerate() {
            row[..LABEL_WIDTH as usize * 4].fill((y % 251) as u8);
            row[LABEL_WIDTH as usize * 4..].fill(255);
        }
        copy_labels(&pixels, &mut labels);
        for (y, row) in labels.chunks_exact(LABEL_WIDTH as usize * 4).enumerate() {
            assert!(row.iter().all(|&byte| byte == (y % 251) as u8));
        }
    }

    #[test]
    #[ignore = "requires local normalized HUD frames and the Windows Chinese OCR engine"]
    fn recorded_phone_hud_frames_match_the_visible_page() {
        assert!(contextual_phone_wheel());
        let dir = std::path::PathBuf::from(std::env::var_os("VICTORY_PHONE_TEST_FRAMES").expect("fixture directory"));
        // SAFETY: initialize the test thread's WinRT apartment for the OCR call.
        unsafe { RoInitialize(RO_INIT_MULTITHREADED).unwrap() };
        {
            let engine = OcrEngine::TryCreateFromLanguage(
                &Language::CreateLanguage(&HSTRING::from("zh-Hans-CN")).unwrap(),
            ).unwrap();
            let manifest = std::fs::read_to_string(dir.join("pages.txt")).unwrap();
            let mut labels = vec![0; (LABEL_WIDTH * HEIGHT * 4) as usize];
            let mut seen = [0; 3];
            for line in manifest.lines().filter(|line| !line.is_empty()) {
                let (kind, file) = line.split_once(' ').expect("page and fixture name");
                let (index, expected) = match kind {
                    "home" => (0, Some(PhonePage::Home)),
                    "app" => (1, Some(PhonePage::App)),
                    "unknown" => (2, None),
                    _ => panic!("unknown classification {kind}"),
                };
                let pixels = std::fs::read(dir.join(file)).unwrap();
                assert_eq!(pixels.len(), PIXEL_BYTES);
                assert_eq!(recognize(&engine, &pixels, &mut labels).and_then(PageEvidence::page), expected, "{file}");
                seen[index] += 1;
            }
            assert!(seen.iter().all(|&n| n > 0));
            eprintln!("matched captured HUDs: {} home, {} app, {} unknown", seen[0], seen[1], seen[2]);
        }
        // SAFETY: this test thread owns the successful initialization above.
        unsafe { RoUninitialize() };
    }

    #[test]
    fn phone_home_requires_all_three_prompts_on_one_screen() {
        let reported_page = |text, contextual| classify(text, contextual, false).page();
        let home = "提 醒 事 项 0\n选 择 Z\n退 出 X";
        assert_eq!(reported_page(home, false), Some(PhonePage::Home));
        assert_eq!(reported_page(home, true), Some(PhonePage::Home));
        for text in [
            "退出 X",
            "选择 Z\n退出 X",
            "提醒事项\n退出",
            "提醒事项\n选择",
            "提醒事项\n选择\n退出\n返回",
            "选择 Z",
            "",
        ] {
            assert_eq!(reported_page(text, true), None, "{text:?}");
        }
        for text in ["选择 Z\n返回 X", "滚动\n返回 X", "标 签 页 0 0 查 看 评 论 返 回"] {
            assert_eq!(reported_page(text, true), Some(PhonePage::App), "{text:?}");
        }
        assert_eq!(reported_page("", false), Some(PhonePage::App));
    }

    #[test]
    fn direct_app_labels_do_not_require_both_old_app_prompts() {
        for text in ["返回 X", "滚 动", "标签页", "查看评论", "选择 Z\n返回 X\n退出", "提醒事项\n返回"] {
            assert_eq!(classify(text, true, true), PageEvidence::App, "{text}");
        }
        assert_eq!(classify("提醒事项 选择 退出", true, true), PageEvidence::Home);
        assert_eq!(classify("提醒事项 退出", true, true), PageEvidence::PossibleHome);
        assert_eq!(classify("选择 退出", true, true), PageEvidence::PossibleHome);
        assert_eq!(classify("退出", true, true), PageEvidence::Unclassified);
    }

    #[test]
    fn direct_open_without_labels_can_infer_app_but_an_ocr_failure_cannot() {
        let start = Instant::now();
        let mut page = ConfirmedPage::default();
        page.observe_capture(None, start, true);
        page.observe_capture(Some(PageEvidence::Unclassified), start + SAMPLE_INTERVAL, true);
        assert_eq!(page.page(start + SAMPLE_INTERVAL), None);
        page.observe_capture(Some(PageEvidence::Unclassified), start + 2 * SAMPLE_INTERVAL, true);
        assert_eq!(page.page(start + 2 * SAMPLE_INTERVAL), Some(PhonePage::App));
        page.observe_capture(Some(PageEvidence::Home), start + 3 * SAMPLE_INTERVAL, true);
        assert_eq!(page.page(start + 3 * SAMPLE_INTERVAL), Some(PhonePage::Home));
        for i in 4..9 {
            page.observe_capture(Some(PageEvidence::Unclassified), start + i * SAMPLE_INTERVAL, true);
            assert_eq!(page.page(start + i * SAMPLE_INTERVAL), None);
        }
    }

    #[test]
    fn partial_home_and_navigation_keep_unclassified_hud_from_becoming_app() {
        let at = Instant::now();
        let mut page = ConfirmedPage::default();
        page.observe_capture(Some(PageEvidence::PossibleHome), at, true);
        for i in 1..3 {
            page.observe_capture(Some(PageEvidence::Unclassified), at + i * SAMPLE_INTERVAL, true);
            assert_eq!(page.page(at + i * SAMPLE_INTERVAL), None);
        }
        page.observe_capture(Some(PageEvidence::Home), at + 3 * SAMPLE_INTERVAL, true);
        page.begin_change();
        for i in 4..8 {
            page.observe_capture(Some(PageEvidence::Unclassified), at + i * SAMPLE_INTERVAL, true);
            assert_eq!(page.page(at + i * SAMPLE_INTERVAL), None);
        }
        page.observe_capture(Some(PageEvidence::App), at + 8 * SAMPLE_INTERVAL, true);
        assert_eq!(page.page(at + 8 * SAMPLE_INTERVAL), Some(PhonePage::App));
    }

    #[test]
    fn one_unambiguous_sample_recognizes_the_phone_and_recovers_after_a_miss() {
        let opened = Instant::now();
        let at = |n| opened + SAMPLE_INTERVAL * n;
        let mut current = ConfirmedPage::default();
        let mut observe = |n, page| {
            current.observe(page, at(n));
            current.page(at(n))
        };
        assert_eq!(observe(0, Some(PhonePage::Home)), Some(PhonePage::Home));
        assert_eq!(observe(1, Some(PhonePage::Home)), Some(PhonePage::Home));
        assert_eq!(observe(2, None), None);
        assert_eq!(observe(3, None), None);
        assert_eq!(observe(4, Some(PhonePage::Home)), Some(PhonePage::Home));
        assert_eq!(observe(5, Some(PhonePage::Home)), Some(PhonePage::Home));
        assert_eq!(observe(6, Some(PhonePage::App)), Some(PhonePage::App));
        assert_eq!(observe(7, Some(PhonePage::App)), Some(PhonePage::App));
        assert_eq!(current.page(at(7) + MAX_AGE), None);
    }

    #[test]
    fn a_transition_can_show_an_old_hud_but_a_new_signature_is_immediate() {
        let now = Instant::now();
        let mut page = ConfirmedPage::default();
        page.observe(Some(PhonePage::Home), now);
        page.begin_change();
        let at = now + SAMPLE_INTERVAL;
        page.observe(Some(PhonePage::Home), at);
        assert_eq!(page.page(at), None);
        page.observe(Some(PhonePage::App), at + SAMPLE_INTERVAL);
        assert_eq!(page.page(at + SAMPLE_INTERVAL), Some(PhonePage::App));
        // The Back button can lead to another screen inside the same app.
        page.begin_change();
        let at = at + 2 * SAMPLE_INTERVAL;
        page.observe(Some(PhonePage::App), at);
        assert_eq!(page.page(at), None);
        page.observe(None, at + SAMPLE_INTERVAL);
        page.observe(Some(PhonePage::App), at + 2 * SAMPLE_INTERVAL);
        assert_eq!(page.page(at + 2 * SAMPLE_INTERVAL), None);
        page.observe(Some(PhonePage::App), at + 3 * SAMPLE_INTERVAL);
        assert_eq!(page.page(at + 3 * SAMPLE_INTERVAL), Some(PhonePage::App));
    }

    #[test]
    fn contextual_phone_ignores_captures_requested_before_the_transition() {
        let before = Instant::now();
        let opened = before + SAMPLE_INTERVAL;
        assert!(!Request { window: 6, at: before }.belongs_to(6, opened));
        assert!(!Request { window: 7, at: opened }.belongs_to(6, opened));
        assert!(Request { window: 6, at: opened }.belongs_to(6, opened));
    }

    #[test]
    fn phone_home_waits_out_one_missed_read_and_recognizes_a_real_app() {
        let opened = Instant::now();
        let frame = |number| opened + SAMPLE_INTERVAL * number;
        let mut tracker = PageTracker::default();
        assert_eq!(tracker.current(opened, opened), (PhonePage::App, true));
        assert_eq!(tracker.current(opened, opened + MAX_AGE), (PhonePage::App, false));
        tracker.observe(PhonePage::Home, frame(1));
        tracker.observe(PhonePage::App, frame(2));
        assert_eq!(tracker.current(opened, frame(2)), (PhonePage::Home, true));
        tracker.observe(PhonePage::Home, frame(3));
        assert_eq!(tracker.current(opened, frame(3)), (PhonePage::Home, false));
        tracker.observe(PhonePage::App, frame(4));
        tracker.observe(PhonePage::App, frame(5));
        assert_eq!(tracker.current(opened, frame(5)), (PhonePage::App, false));
        tracker.observe(PhonePage::Home, frame(6));
        assert_eq!(tracker.current(opened, frame(6)), (PhonePage::Home, false));
    }
}

