// SPDX-License-Identifier: GPL-3.0-or-later
//! Tests that drive the real windows, with a stand-in for omatel-agent.
//! They need a display and a private session bus, so plain `cargo test`
//! skips them: run `scripts/ui-tests.sh`, which gives each one a headless
//! Weston, its own bus and fictional demo data.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::{gio, glib};
use gtk4 as gtk;
use libadwaita as adw;
use omatel_api::CallInfo;
use omatel_store::{CallDirection, CallOutcome, CallRecord};
use zbus::zvariant::OwnedObjectPath;

use crate::app::Ui;
use crate::car::{Origin, CLOSE_CAR_ACTION, OPEN_CAR_ACTION};
use crate::lock::LockProbe;

const NUMBER: &str = "+12025550142";

// ---- the stand-in agent --------------------------------------------------

#[derive(Default)]
struct AgentState {
    refuse: AtomicBool,
    /// Take Dial calls without answering them.
    stall: AtomicBool,
    dialed: Mutex<Vec<String>>,
    calls: Mutex<Vec<CallInfo>>,
}

struct Agent(Arc<AgentState>);

#[zbus::interface(name = "org.omamobile.Phone1")]
impl Agent {
    async fn dial(&self, number: String) -> zbus::fdo::Result<String> {
        self.0.dialed.lock().unwrap().push(number);
        if self.0.stall.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        if self.0.refuse.load(Ordering::SeqCst) {
            return Err(zbus::fdo::Error::Failed("no network".into()));
        }
        Ok("test/out".into())
    }
    fn answer(&self, _id: String) -> zbus::fdo::Result<()> {
        Err(zbus::fdo::Error::Failed("gone".into()))
    }
    fn list_calls(&self) -> Vec<CallInfo> {
        self.0.calls.lock().unwrap().clone()
    }
    #[zbus(property)]
    fn emergency_numbers(&self) -> Vec<String> {
        Vec::new()
    }
}

struct Bus {
    conn: zbus::blocking::Connection,
    state: Arc<AgentState>,
}

impl Bus {
    fn start(state: AgentState) -> Self {
        let state = Arc::new(state);
        let conn = zbus::blocking::connection::Builder::session()
            .unwrap()
            .serve_at(omatel_api::PHONE_PATH, Agent(state.clone()))
            .unwrap()
            .name(omatel_api::PHONE_NAME)
            .unwrap()
            .build()
            .unwrap();
        Self { conn, state }
    }

    fn incoming_call(&self) {
        self.conn
            .emit_signal(
                None::<&str>,
                omatel_api::PHONE_PATH,
                omatel_api::PHONE_NAME,
                "IncomingCall",
                &("in", NUMBER, ""),
            )
            .unwrap();
    }

    fn call_log_changed(&self) {
        self.conn
            .emit_signal(
                None::<&str>,
                omatel_api::PHONE_PATH,
                omatel_api::PHONE_NAME,
                "CallLogChanged",
                &(),
            )
            .unwrap();
    }
}

// ---- driving the windows -------------------------------------------------

fn start() -> Rc<Ui> {
    assert!(
        std::env::var_os("OMAPHONE_UI_TESTS").is_some(),
        "run scripts/ui-tests.sh: these tests open windows"
    );
    adw::init().unwrap();
    let app = adw::Application::builder()
        .application_id("org.omamobile.Phone.Test")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    let slot = Rc::new(std::cell::RefCell::new(None));
    crate::car::install_actions(&app, slot.clone());
    app.register(gio::Cancellable::NONE).unwrap();
    let ui = Ui::build(&app);
    *slot.borrow_mut() = Some(ui.clone());
    ui.fake_lock.set(Some(false));
    ui
}

/// The app with only the car window open, on an unlocked phone.
fn start_car() -> Rc<Ui> {
    let ui = start();
    ui.app.activate_action(OPEN_CAR_ACTION, None);
    assert_eq!(windows(&ui), ["Phone (Car)"]);
    ui
}

fn start_car_with(state: AgentState) -> (Rc<Ui>, Bus) {
    let bus = Bus::start(state);
    let ui = start_car();
    wait_for("the agent", || ui.available.get());
    // The signal subscriptions run beside the first check of the agent.
    run_for(300);
    (ui, bus)
}

fn wait_for(what: &str, done: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        glib::MainContext::default().iteration(false);
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn run_for(ms: u64) {
    let end = Instant::now() + Duration::from_millis(ms);
    wait_for("time to pass", || Instant::now() >= end);
}

/// The windows keeping the app running, sorted by title.
fn windows(ui: &Ui) -> Vec<String> {
    let mut w: Vec<String> = ui
        .app
        .windows()
        .iter()
        .filter_map(|w| w.title().map(Into::into))
        .collect();
    w.sort();
    w
}

fn descendants(root: &gtk::Widget) -> Vec<gtk::Widget> {
    let mut all = vec![root.clone()];
    let mut child = root.first_child();
    while let Some(c) = child {
        all.extend(descendants(&c));
        child = c.next_sibling();
    }
    all
}

/// Whether a label in this window says this, on a page that is showing.
fn says(root: &impl IsA<gtk::Widget>, text: &str) -> bool {
    descendants(root.upcast_ref())
        .iter()
        .filter_map(|w| w.downcast_ref::<gtk::Label>())
        .any(|l| l.is_mapped() && l.text() == text)
}

fn car<T>(ui: &Ui, f: impl FnOnce(&crate::car::CarWindow) -> T) -> T {
    f(ui.car.borrow().as_ref().expect("car window"))
}

fn car_says(ui: &Ui, text: &str) -> bool {
    car(ui, |c| c.window.clone()).is_visible() && says(&car(ui, |c| c.window.clone()), text)
}

fn car_page(ui: &Ui) -> String {
    car(ui, |c| c.top.visible_child_name().unwrap().into())
}

fn press_call(ui: &Ui) {
    car(ui, |c| c.call_button.clone()).emit_clicked();
}

fn car_dialpad(ui: &Ui) -> String {
    car(ui, |c| c.dial_text.borrow().clone())
}

fn call(id: &str, direction: &str, state: &str) -> CallInfo {
    CallInfo {
        id: id.into(),
        number: NUMBER.into(),
        name: String::new(),
        direction: direction.into(),
        state: state.into(),
        started_ms: 1_700_000_000_000,
        answered_ms: if state == "active" {
            omatel_store::now_ms()
        } else {
            0
        },
    }
}

fn log_call(ui: &Ui, direction: CallDirection, outcome: CallOutcome, started_at: i64) {
    let record = CallRecord {
        id: 0,
        number: NUMBER.into(),
        raw_number: NUMBER.into(),
        direction,
        outcome,
        started_at,
        answered_at: None,
        ended_at: Some(started_at + 1000),
        duration: 0,
        seen: true,
    };
    ui.log.as_ref().unwrap().insert(&record).unwrap();
}

// ---- 1: a live call keeps a window ---------------------------------------

#[test]
#[ignore = "needs scripts/ui-tests.sh"]
fn closing_the_car_during_a_call_opens_the_phone() {
    let ui = start_car();
    ui.on_call_state(call("a", "outgoing", "active"));
    ui.app.activate_action(CLOSE_CAR_ACTION, None);
    assert_eq!(windows(&ui), ["Phone"]);
    assert!(ui.window.is_visible());
    assert_eq!(ui.top.visible_child_name().as_deref(), Some("call"));
}

#[test]
#[ignore = "needs scripts/ui-tests.sh"]
fn the_close_button_during_a_call_opens_the_phone() {
    let ui = start_car();
    ui.on_call_state(call("a", "outgoing", "active"));
    car(&ui, |c| c.window.clone()).close();
    assert_eq!(windows(&ui), ["Phone"]);
    assert!(ui.window.is_visible());
}

#[test]
#[ignore = "needs scripts/ui-tests.sh"]
fn closing_the_car_while_dialing_opens_the_phone() {
    let (ui, bus) = start_car_with(AgentState {
        stall: true.into(),
        ..Default::default()
    });
    ui.dial_from(Origin::Car, NUMBER);
    wait_for("Dial", || !bus.state.dialed.lock().unwrap().is_empty());
    ui.close_car_window();
    assert_eq!(windows(&ui), ["Phone"]);
}

#[test]
#[ignore = "needs scripts/ui-tests.sh"]
fn closing_the_car_without_a_call_ends_the_app() {
    let ui = start_car();
    ui.close_car_window();
    assert_eq!(windows(&ui), [""; 0]);

    // With the phone window open too, that one stays.
    ui.present_phone();
    ui.open_car_window();
    assert_eq!(windows(&ui), ["Phone", "Phone (Car)"]);
    ui.close_car_window();
    assert_eq!(windows(&ui), ["Phone"]);
}

// ---- 2: incoming calls ---------------------------------------------------

#[test]
#[ignore = "needs scripts/ui-tests.sh"]
fn an_incoming_call_shows_in_both_windows() {
    let (ui, bus) = start_car_with(AgentState::default());
    bus.incoming_call();
    wait_for("the call", || !ui.calls.borrow().is_empty());
    assert_eq!(windows(&ui), ["Phone", "Phone (Car)"]);
    assert!(ui.window.is_visible());
    assert_eq!(ui.top.visible_child_name().as_deref(), Some("incoming"));
    assert_eq!(car_page(&ui), "incoming");
}

#[test]
#[ignore = "needs scripts/ui-tests.sh"]
fn a_call_already_ringing_opens_the_phone() {
    let bus = Bus::start(AgentState {
        calls: Mutex::new(vec![call("in", "incoming", "ringing-in")]),
        ..Default::default()
    });
    let ui = start_car();
    wait_for("the phone window", || ui.phone_open.get());
    assert_eq!(car_page(&ui), "incoming");
    drop(bus);
}

// ---- 3: errors -----------------------------------------------------------

#[test]
#[ignore = "needs scripts/ui-tests.sh"]
fn call_errors_show_in_the_window_the_call_came_from() {
    let ui = start_car();
    ui.present_phone();
    let down = "Phone service isn't running";
    let toast = |root: &adw::ToastOverlay, text: &str| {
        descendants(root.upcast_ref())
            .iter()
            .filter(|w| w.css_name() == "toast")
            .any(|t| says(t, text))
    };
    let car_toasts = car(&ui, |c| c.toasts.clone());

    ui.dial_from(Origin::Car, NUMBER);
    wait_for("the car's error", || toast(&car_toasts, down));
    assert!(!toast(&ui.toasts, down));

    let bus = Bus::start(AgentState {
        refuse: true.into(),
        ..Default::default()
    });
    wait_for("the agent", || ui.available.get());
    ui.dial(NUMBER);
    let refused = "Couldn't call: no network";
    wait_for("the phone's error", || toast(&ui.toasts, refused));
    run_for(300);
    assert!(!toast(&car_toasts, refused));
    drop(bus);
}

#[test]
#[ignore = "needs scripts/ui-tests.sh"]
fn a_refused_call_shows_in_the_car() {
    let (ui, _bus) = start_car_with(AgentState {
        refuse: true.into(),
        ..Default::default()
    });
    ui.car_set_dial_text(NUMBER);
    press_call(&ui);
    wait_for("the refusal", || car_says(&ui, "Couldn't call: no network"));
    assert_eq!(car_dialpad(&ui), NUMBER, "kept, to try again");
}

#[test]
#[ignore = "needs scripts/ui-tests.sh"]
fn a_failed_answer_shows_in_the_car() {
    let (ui, _bus) = start_car_with(AgentState::default());
    ui.on_call_state(call("in", "incoming", "ringing-in"));
    ui.answer(Origin::Car);
    wait_for("the answer error", || car_says(&ui, "Couldn't answer"));
}

// ---- 4: the lock ---------------------------------------------------------

#[test]
#[ignore = "needs scripts/ui-tests.sh"]
fn a_locked_phone_hides_history_and_blocks_calls() {
    let (ui, bus) = start_car_with(AgentState::default());
    let texts = |ui: &Ui| -> Vec<String> {
        car(ui, |c| [c.favorites.clone(), c.recents.clone()])
            .iter()
            .flat_map(|b| descendants(b.upcast_ref()))
            .filter_map(|w| w.downcast::<gtk::Label>().ok())
            .map(|l| l.text().into())
            .collect()
    };
    let buttons = |ui: &Ui| -> usize {
        car(ui, |c| [c.favorites.clone(), c.recents.clone()])
            .iter()
            .flat_map(|b| descendants(b.upcast_ref()))
            .filter(|w| w.is::<gtk::Button>())
            .count()
    };
    let unlocked = texts(&ui);
    assert!(buttons(&ui) > 2, "the demo data has favorites and recents");

    ui.car_set_dial_text(NUMBER);
    ui.fake_lock.set(Some(true));
    wait_for("the lock", || ui.locked.get());
    assert_eq!(buttons(&ui), 0);
    let locked = texts(&ui);
    assert_eq!(locked.iter().filter(|t| *t == "Phone is locked").count(), 2);
    assert!(!locked.iter().any(|t| unlocked.contains(t)));
    assert_eq!(car_dialpad(&ui), "", "a typed number is hidden too");

    // A log change while locked must not bring them back.
    ui.refresh_recents();
    ui.refresh_favorites();
    assert_eq!(buttons(&ui), 0);

    // Neither a typed number nor the last one dialled can be called.
    press_call(&ui);
    assert_eq!(car_dialpad(&ui), "");
    ui.car_set_dial_text(NUMBER);
    press_call(&ui);
    wait_for("the reason", || car_says(&ui, "Unlock your phone to call"));
    assert!(bus.state.dialed.lock().unwrap().is_empty());

    // Calls can still be answered and ended.
    ui.on_call_state(call("in", "incoming", "ringing-in"));
    assert_eq!(car_page(&ui), "incoming");
    ui.on_call_state(call("in", "incoming", "active"));
    assert_eq!(car_page(&ui), "call");
    assert!(car(&ui, |c| c.hangup.is_sensitive()));

    ui.fake_lock.set(Some(false));
    wait_for("the unlock", || !ui.locked.get());
    assert_eq!(texts(&ui), unlocked);
}

#[test]
#[ignore = "needs scripts/ui-tests.sh"]
fn a_reopened_car_window_starts_locked_until_the_first_answer() {
    let ui = start();
    ui.fake_lock.set(None);
    ui.open_car_window();
    assert!(ui.locked.get());
    // No Hyprland and no lock hint here: another desktop, unlocked.
    wait_for("the first answer", || !ui.locked.get());
    ui.close_car_window();
    wait_for("the watch to stop", || !ui.lock_watched.get());
    ui.open_car_window();
    assert!(ui.locked.get());
}

struct LoginUser;
#[zbus::interface(name = "org.freedesktop.login1.User")]
impl LoginUser {
    #[zbus(property)]
    fn display(&self) -> (String, OwnedObjectPath) {
        let path = OwnedObjectPath::try_from("/org/freedesktop/login1/session/_31").unwrap();
        ("1".into(), path)
    }
}

struct LoginSession(Arc<AtomicBool>);
#[zbus::interface(name = "org.freedesktop.login1.Session")]
impl LoginSession {
    #[zbus(property)]
    fn locked_hint(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

struct Saver(Arc<AtomicBool>);
#[zbus::interface(name = "org.freedesktop.ScreenSaver")]
impl Saver {
    fn get_active(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

#[test]
#[ignore = "needs scripts/ui-tests.sh"]
fn the_lock_hints_are_read_over_dbus() {
    let (hint, saver) = (Arc::<AtomicBool>::default(), Arc::<AtomicBool>::default());
    let _login = zbus::blocking::connection::Builder::session()
        .unwrap()
        .serve_at("/org/freedesktop/login1/user/self", LoginUser)
        .unwrap()
        .serve_at(
            "/org/freedesktop/login1/session/_31",
            LoginSession(hint.clone()),
        )
        .unwrap()
        .serve_at("/org/freedesktop/ScreenSaver", Saver(saver.clone()))
        .unwrap()
        .name("org.freedesktop.login1")
        .unwrap()
        .name("org.freedesktop.ScreenSaver")
        .unwrap()
        .build()
        .unwrap();
    glib::MainContext::default().block_on(async {
        let bus = zbus::Connection::session().await.unwrap();
        let probe = LockProbe::on_buses(bus.clone(), bus);
        assert!(!probe.locked().await);
        hint.store(true, Ordering::SeqCst);
        assert!(probe.locked().await);
        hint.store(false, Ordering::SeqCst);
        assert!(!probe.locked().await);
        saver.store(true, Ordering::SeqCst);
        assert!(probe.locked().await);
    });
}

// ---- 5: the car's own dialpad ----------------------------------------------

#[test]
#[ignore = "needs scripts/ui-tests.sh"]
fn call_on_an_empty_car_dialpad_fills_the_cars() {
    let (ui, bus) = start_car_with(AgentState::default());
    log_call(
        &ui,
        CallDirection::Out,
        CallOutcome::Answered,
        omatel_store::now_ms() + 1000,
    );
    press_call(&ui);
    assert_eq!(car_dialpad(&ui), NUMBER);
    assert_eq!(*ui.dial_text.borrow(), "");
    assert!(bus.state.dialed.lock().unwrap().is_empty());
}

#[test]
#[ignore = "needs scripts/ui-tests.sh"]
fn a_placed_car_call_clears_the_cars_dialpad() {
    let (ui, bus) = start_car_with(AgentState::default());
    ui.set_dial_text("202");
    ui.car_set_dial_text(NUMBER);
    press_call(&ui);
    wait_for("the call", || car_page(&ui) == "call");
    assert_eq!(*bus.state.dialed.lock().unwrap(), [NUMBER]);
    assert_eq!(car_dialpad(&ui), "");
    assert_eq!(*ui.dial_text.borrow(), "202", "the phone's is left alone");
}

// ---- 6: the in-call keypad -------------------------------------------------

#[test]
#[ignore = "needs scripts/ui-tests.sh"]
fn the_keypad_keeps_end_call_and_itself_on_screen() {
    let ui = start_car();
    ui.on_call_state(call("a", "outgoing", "active"));
    let (win, keypad, mute, hangup, page) = car(&ui, |c| {
        (
            c.window.clone(),
            c.keypad.clone(),
            c.mute.clone(),
            c.hangup.clone(),
            c.top.child_by_name("call").unwrap(),
        )
    });
    wait_for("the call page", || hangup.is_mapped() && mute.is_mapped());
    keypad.set_active(true);
    run_for(600);
    assert!(hangup.is_mapped() && keypad.is_mapped() && !mute.is_mapped());
    assert!(hangup.is_sensitive() && keypad.is_sensitive());
    let (_, needs) = page.preferred_size();
    assert!(
        needs.width() <= 800 && needs.height() <= 480,
        "needs {}x{}",
        needs.width(),
        needs.height()
    );
    for w in [hangup.upcast_ref::<gtk::Widget>(), keypad.upcast_ref()] {
        let b = w.compute_bounds(&win).unwrap();
        assert!(b.y() >= 0.0 && b.y() + b.height() <= win.height() as f32);
    }
    keypad.set_active(false);
    assert!(mute.is_mapped());
    run_for(600);
    assert_eq!(
        win.height(),
        480,
        "swapping the two must not grow the window"
    );
}

#[test]
#[ignore = "needs scripts/ui-tests.sh"]
fn every_call_starts_with_the_keypad_closed() {
    let ui = start_car();
    let open_keypad = || {
        car(&ui, |c| c.keypad.clone()).set_active(true);
        ui.send_dtmf('5');
        assert_eq!(car(&ui, |c| c.dtmf_digits.text()), "5");
    };
    let assert_reset = || {
        assert!(!car(&ui, |c| c.keypad.is_active()));
        assert_eq!(car(&ui, |c| c.dtmf_digits.text()), "");
        assert_eq!(ui.call.dtmf_digits.text(), "");
    };
    ui.on_call_state(call("a", "outgoing", "active"));
    open_keypad();
    ui.on_call_state(call("a", "outgoing", "terminated"));
    assert_reset();

    // A second call takes over from one whose keypad is open.
    ui.on_call_state(call("b", "outgoing", "active"));
    open_keypad();
    ui.on_call_state(call("c", "incoming", "waiting"));
    assert_reset();

    // More news of the same call leaves its keypad alone.
    ui.on_call_state(call("c", "incoming", "active"));
    open_keypad();
    ui.on_call_state(call("c", "incoming", "active"));
    assert!(car(&ui, |c| c.keypad.is_active()));
}

// ---- 7: how a call ended ---------------------------------------------------

#[test]
#[ignore = "needs scripts/ui-tests.sh"]
fn the_car_shows_how_a_call_ended() {
    let (ui, bus) = start_car_with(AgentState::default());
    let cases = [
        ("incoming", CallOutcome::Missed, "Missed call"),
        ("incoming", CallOutcome::Rejected, "Call declined"),
        ("outgoing", CallOutcome::Failed, "Call failed"),
    ];
    let started = Cell::new(omatel_store::now_ms() + 1000);
    for (direction, outcome, text) in cases {
        started.set(started.get() + 1000);
        let incoming = direction == "incoming";
        let mut c = call(
            text,
            direction,
            if incoming { "ringing-in" } else { "dialing" },
        );
        c.started_ms = started.get();
        ui.on_call_state(c.clone());
        assert_eq!(car_page(&ui), if incoming { "incoming" } else { "call" });

        c.state = "terminated".into();
        ui.on_call_state(c);
        assert_eq!(car_page(&ui), "call", "Answer and Decline go at once");
        assert_eq!(car(&ui, |c| c.call_status.text()), "Call ended");
        assert!(!car(&ui, |c| c.hangup.is_sensitive()));

        // The agent logs the call, then says so.
        let dir = if incoming {
            CallDirection::In
        } else {
            CallDirection::Out
        };
        log_call(&ui, dir, outcome, started.get());
        bus.call_log_changed();
        wait_for(text, || car(&ui, |c| c.call_status.text() == text));
        assert_eq!(ui.call.status.text(), text);
        wait_for("the tabs", || car_page(&ui) == "main");
    }
}
