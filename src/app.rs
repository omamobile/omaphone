// SPDX-License-Identifier: GPL-3.0-or-later
//! The window, the connection to the agent (org.omamobile.Phone1), the
//! call and answer pages, command lines from other launches, and the test
//! script. The tabs are in `views.rs`, pushed pages in `pages.rs`.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use clap::Parser;
use futures_util::StreamExt;
use gtk::{gio, glib};
use gtk4 as gtk;
use libadwaita as adw;
use omatel_api::{CallInfo, Messages1Proxy, Phone1Proxy};
use omatel_contacts::{number, vcard, AddressBook, ImportReport};
use omatel_store::{BlockList, CallLog};

use crate::script::{self, Step};
use crate::util::{self, End, Seen};
use crate::Cli;

pub const APP_ID: &str = "org.omamobile.Phone";

/// The empty Contacts tab's hint.
pub const NO_CONTACTS_HINT: &str =
    "Export a .vcf from Google Contacts or iCloud, then import it here.";

/// Where to get a .vcf, shown before the file chooser.
const IMPORT_HELP: &str = "Choose a .vcf file. To get one:\n\n\
<b>Google Contacts</b>: on contacts.google.com, select the contacts (or none, for all), \
then Export (in the menu ⋮ or the sidebar), choose vCard (for iOS Contacts) and Export.\n\n\
<b>iCloud</b>: on icloud.com/contacts, select the contacts (Ctrl+A for all), \
then the ⋯ (or gear) menu, Export vCard.\n\n\
<b>iPhone or Mac</b>: in Contacts, select the contacts, then File, Export, Export vCard \
(on a Mac), or share a contact as a card (on an iPhone).\n\n\
Contacts already here are merged, not duplicated.";

const EXTRA_CSS: &str = "
.incall-page, .incoming-page { padding: 24px 16px; }
.dtmf-digits { font-size: 22px; font-feature-settings: \"tnum\"; }
.emergency-title { font-size: 26px; font-weight: 700; }
.favorite-tile { padding: 10px 4px; border-radius: 16px; }
.hang-up-note { font-size: 17px; font-weight: 600; color: var(--error-color); }
.hang-up-note.waiting { color: inherit; }
.route-note { font-size: 12px; opacity: 0.7; }
.call-button, .hangup-button { padding: 0; min-width: 76px; min-height: 76px; }
.incall-toggle { padding: 0; }
/* The drop under the text cursor is a small surface of its own, and
   libadwaita's top padding puts it 24px up from the bottom of the text. In
   a one-line row that covers the text, so a tap within 30px either side of
   the cursor goes to the drop and the cursor stays where it is. The drop
   itself is drawn in the same place. */
cursor-handle.insertion-cursor { padding-top: 0; }
/* After touch, no hover or press look on the tabs that aren't selected:
   GTK leaves :hover on the widget under the last touch point, or under a
   pointer that never moved once the layout shifts, and on the tab bar it
   looks like a second selected tab. See Ui::watch_touch. */
window.touch-input viewswitcherbar button.toggle:not(:checked):hover,
window.touch-input viewswitcherbar button.toggle:not(:checked):active {
  background-color: transparent;
  box-shadow: none;
}
";

pub fn run() -> glib::ExitCode {
    let app = adw::Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::HANDLES_COMMAND_LINE)
        .build();
    let ui: Rc<RefCell<Option<Rc<Ui>>>> = Rc::new(RefCell::new(None));
    app.connect_command_line(move |app, cmdline| {
        let mut args: Vec<OsString> = cmdline.arguments();
        if args.get(1).is_some_and(|a| a == "--") {
            args.remove(1);
        }
        let mut cli = match Cli::try_parse_from(&args) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("{e}");
                return glib::ExitCode::FAILURE;
            }
        };
        // Relative paths are relative to the launching process, which may
        // not be this one.
        if let Some(cwd) = cmdline.cwd() {
            if let Some(p) = cli.import.take() {
                cli.import = Some(cwd.join(p));
            }
            if let Some(u) = &cli.uri {
                if let Some(p) = util::vcard_path(u).filter(|p| p.is_relative()) {
                    cli.uri = Some(cwd.join(p).to_string_lossy().into_owned());
                }
            }
        }
        let current = ui.borrow().clone();
        let ui = match current {
            Some(u) => u,
            None => {
                let u = Ui::build(app);
                *ui.borrow_mut() = Some(u.clone());
                u
            }
        };
        ui.handle(cli);
        glib::ExitCode::SUCCESS
    });
    // Our arguments go behind "--" so GApplication passes them through
    // untouched, to this instance or to the one already running.
    let mut args: Vec<String> = std::env::args().take(1).collect();
    args.push("--".into());
    args.extend(std::env::args().skip(1));
    app.run_with_args(&args)
}

/// How long the agent may take to say which calls there are.
const ANSWER_IN: Duration = Duration::from_secs(5);
/// Between two looks for a call that may have ended.
const LOOK_AGAIN: Duration = Duration::from_secs(3);

/// A call that wasn't hung up when asked, or that may have ended.
#[derive(Clone, Default)]
pub struct Doubt {
    /// The look for the call that counts; older ones give up.
    turn: u64,
    /// The user tried to hang it up.
    hung_up: bool,
    /// The try that may still work: when it was made, and its number. A
    /// refusal of a later one says nothing about it.
    trying: Option<(Instant, u64)>,
    /// What the agent last said about the call.
    end: Option<End>,
    /// The user has left its page. It comes back if the call goes on.
    left: bool,
}

impl Doubt {
    fn tried(&self) -> Option<Duration> {
        self.trying.map(|(since, _)| since.elapsed())
    }
}

/// The widgets of the in-call page.
pub struct CallPage {
    pub root: gtk::Box,
    pub avatar: adw::Avatar,
    pub name: gtk::Label,
    pub number: gtk::Label,
    pub status: gtk::Label,
    pub mute: gtk::ToggleButton,
    pub speaker: gtk::ToggleButton,
    pub keypad: gtk::ToggleButton,
    pub dtmf: gtk::Revealer,
    pub dtmf_digits: gtk::Label,
    pub route_note: gtk::Label,
    /// The call wasn't hung up, or nobody can tell.
    pub hangup_note: gtk::Label,
    pub hangup: gtk::Button,
    /// Leaves the page while nobody can tell about the call.
    pub leave: gtk::Button,
}

pub struct IncomingPage {
    pub root: gtk::Box,
    pub avatar: adw::Avatar,
    pub name: gtk::Label,
    pub number: gtk::Label,
    pub replies: gtk::Revealer,
    pub replies_list: gtk::ListBox,
}

pub struct Ui {
    pub app: adw::Application,
    pub window: adw::ApplicationWindow,
    pub toasts: adw::ToastOverlay,
    pub top: gtk::Stack,
    pub nav: adw::NavigationView,
    pub views: adw::ViewStack,
    pub banner: adw::Banner,
    pub header_add: gtk::Button,
    pub header_menu: gtk::MenuButton,
    // Keypad tab
    pub dial_text: RefCell<String>,
    pub display: gtk::Label,
    pub suggestions: gtk::ListBox,
    pub call_button: gtk::Button,
    // Other tabs
    pub favorites: gtk::Box,
    pub recents: gtk::Box,
    pub contacts_list: gtk::ListBox,
    pub contacts_search: gtk::SearchEntry,
    pub contacts_empty: adw::StatusPage,
    /// "Import contacts…" on the empty Contacts tab.
    pub contacts_empty_import: gtk::Button,
    /// "Import contacts…" under the contacts list.
    pub contacts_list_import: gtk::Button,
    pub contacts_stack: gtk::Stack,
    pub call: CallPage,
    pub incoming: IncomingPage,
    pub emergency: gtk::Box,
    // Data
    pub book: RefCell<AddressBook>,
    pub log: Option<CallLog>,
    pub blocked: Option<BlockList>,
    pub region: String,
    pub phone: RefCell<Option<Phone1Proxy<'static>>>,
    pub messages: RefCell<Option<Messages1Proxy<'static>>>,
    pub available: Cell<bool>,
    pub emergency_numbers: RefCell<Vec<String>>,
    /// Every call the agent told us about, by ID.
    pub calls: RefCell<HashMap<String, CallInfo>>,
    /// The call the call or answer page shows.
    pub shown: RefCell<Option<String>>,
    /// Calls that weren't hung up when asked, or that may have ended.
    pub doubts: RefCell<HashMap<String, Doubt>>,
    /// The turn of the newest news of each call: for a list that of the
    /// question, for a signal that of its arrival. What is older doesn't count.
    pub heard: RefCell<HashMap<String, u64>>,
    /// Counts looks, tries and news in their order.
    pub doubt_turn: Cell<u64>,
    /// Calls injected by the test script (no agent behind them).
    pub fake: Cell<bool>,
    /// Set while code (not the user) moves a toggle.
    pub updating: Cell<bool>,
    pub recent_numbers: RefCell<Vec<String>>,
    pub contact_uids: RefCell<Vec<String>>,
    pub open_contact: RefCell<Option<String>>,
    /// Save on the contact edit page, for the script.
    pub save_contact: glib::WeakRef<gtk::Button>,
    /// A monitor per watched address book directory.
    pub monitors: RefCell<HashMap<PathBuf, gio::FileMonitor>>,
    /// Keeps the Omarchy theme followed.
    pub _theme: RefCell<Option<gio::FileMonitor>>,
    pub reload_pending: RefCell<Option<glib::SourceId>>,
}

impl Ui {
    fn build(app: &adw::Application) -> Rc<Ui> {
        let theme = omatel_theme::install(EXTRA_CSS);
        let settings = omatel_api::settings::Settings::load();
        let region = settings.region(number::default_region);
        let data = omatel_store::data_dir();
        let log = CallLog::open(&data.join("calls.db"))
            .map_err(|e| tracing::warn!(error = %e, "call log unavailable"))
            .ok();
        let blocked = BlockList::open(&data.join("blocked.db"))
            .map_err(|e| tracing::warn!(error = %e, "block list unavailable"))
            .ok();
        let book = AddressBook::open(omatel_contacts::default_root(), &region);

        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title("Phone")
            .default_width(480)
            .default_height(1000)
            .build();
        let views = adw::ViewStack::new();
        // Contacts and its search must fit above the on-screen keyboard; with
        // one size for every page they would need the keypad's.
        views.set_vhomogeneous(false);
        views.set_hhomogeneous(false);
        let nav = adw::NavigationView::new();
        let top = gtk::Stack::builder()
            .hhomogeneous(false)
            .vhomogeneous(false)
            .transition_type(gtk::StackTransitionType::Crossfade)
            .build();
        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&top));
        window.set_content(Some(&toasts));

        let banner = adw::Banner::new("Phone service isn't running");
        let header_add = gtk::Button::from_icon_name("contact-new-symbolic");
        header_add.set_tooltip_text(Some("New contact"));
        let header_menu = gtk::MenuButton::builder()
            .icon_name("open-menu-symbolic")
            .tooltip_text("Menu")
            .build();

        let display = gtk::Label::builder()
            .css_classes(["dial-display"])
            .ellipsize(gtk::pango::EllipsizeMode::Start)
            .height_request(48)
            .build();
        let suggestions = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .valign(gtk::Align::End)
            .build();
        let call_button = gtk::Button::builder()
            .icon_name("call-start-symbolic")
            .css_classes(["call-button"])
            .tooltip_text("Call")
            .halign(gtk::Align::Center)
            .build();

        let contacts_list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .build();
        let contacts_search = gtk::SearchEntry::builder()
            .placeholder_text("Search contacts")
            .build();
        let contacts_empty_import = gtk::Button::builder()
            .label("Import contacts…")
            .css_classes(["pill", "suggested-action"])
            .halign(gtk::Align::Center)
            .action_name("app.import-vcf")
            .build();
        let contacts_empty = adw::StatusPage::builder()
            .icon_name("avatar-default-symbolic")
            .title("No contacts yet")
            .description(NO_CONTACTS_HINT)
            .child(&contacts_empty_import)
            .build();
        let contacts_list_import = gtk::Button::builder()
            .label("Import contacts…")
            .css_classes(["pill"])
            .halign(gtk::Align::Center)
            .margin_top(18)
            .action_name("app.import-vcf")
            .build();

        let ui = Rc::new(Ui {
            app: app.clone(),
            window,
            toasts,
            top,
            nav,
            views,
            banner,
            header_add,
            header_menu,
            dial_text: RefCell::new(String::new()),
            display,
            suggestions,
            call_button,
            favorites: gtk::Box::new(gtk::Orientation::Vertical, 18),
            recents: gtk::Box::new(gtk::Orientation::Vertical, 0),
            contacts_list,
            contacts_search,
            contacts_empty,
            contacts_empty_import,
            contacts_list_import,
            contacts_stack: gtk::Stack::new(),
            call: build_call_page(),
            incoming: build_incoming_page(),
            emergency: gtk::Box::new(gtk::Orientation::Vertical, 18),
            book: RefCell::new(book),
            log,
            blocked,
            region,
            phone: RefCell::new(None),
            messages: RefCell::new(None),
            available: Cell::new(false),
            emergency_numbers: RefCell::new(Vec::new()),
            calls: RefCell::new(HashMap::new()),
            shown: RefCell::new(None),
            doubts: RefCell::default(),
            heard: RefCell::default(),
            doubt_turn: Cell::new(0),
            fake: Cell::new(false),
            updating: Cell::new(false),
            recent_numbers: RefCell::new(Vec::new()),
            contact_uids: RefCell::new(Vec::new()),
            open_contact: RefCell::new(None),
            save_contact: glib::WeakRef::new(),
            monitors: RefCell::new(HashMap::new()),
            _theme: RefCell::new(theme),
            reload_pending: RefCell::new(None),
        });
        ui.assemble();
        ui.watch_contacts();
        ui.set_available(false);
        glib::spawn_future_local(Self::connect(ui.clone()));
        // The call timer.
        let weak = Rc::downgrade(&ui);
        glib::timeout_add_seconds_local(1, move || match weak.upgrade() {
            Some(ui) => {
                ui.tick();
                glib::ControlFlow::Continue
            }
            None => glib::ControlFlow::Break,
        });
        ui
    }

    fn assemble(self: &Rc<Self>) {
        let header = adw::HeaderBar::new();
        header.set_title_widget(Some(&adw::WindowTitle::new("Phone", "")));
        header.pack_end(&self.header_menu);
        header.pack_end(&self.header_add);
        let menu = gio::Menu::new();
        menu.append(Some("Import contacts (.vcf)…"), Some("app.import-vcf"));
        menu.append(Some("Export contacts (.vcf)…"), Some("app.export-vcf"));
        menu.append(Some("Blocked numbers"), Some("app.blocked"));
        menu.append(Some("Clear call history"), Some("app.clear-log"));
        self.header_menu.set_menu_model(Some(&menu));
        self.add_actions();

        let switcher = adw::ViewSwitcherBar::builder()
            .stack(&self.views)
            .reveal(true)
            .build();
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.add_top_bar(&self.banner);
        toolbar.set_content(Some(&self.views));
        toolbar.add_bottom_bar(&switcher);

        self.build_tabs();
        tabs_keep_focus_off_click(&switcher);
        self.watch_touch();
        let root = adw::NavigationPage::new(&toolbar, "Phone");
        root.set_tag(Some("root"));
        self.nav.add(&root);

        self.top.add_named(&self.nav, Some("main"));
        self.top.add_named(&self.call.root, Some("call"));
        self.top.add_named(&self.incoming.root, Some("incoming"));
        self.build_emergency_page();
        self.top.add_named(&self.emergency, Some("emergency"));
        self.top.set_visible_child_name("main");

        let ui = self.clone();
        self.views
            .connect_visible_child_name_notify(move |_| ui.tab_changed());
        let ui = self.clone();
        self.header_add
            .connect_clicked(move |_| ui.edit_contact(None, None));
        self.wire_call_page();
        self.wire_incoming_page();
        self.views.set_visible_child_name("keypad");
        self.tab_changed();
        self.refresh_all();
    }

    /// Tracks whether the last input was touch and puts `touch-input` on
    /// the window while it was, which turns off hover styling on the tab
    /// bar (EXTRA_CSS). A mouse that moves turns it back on.
    fn watch_touch(&self) {
        let mode = RefCell::new(util::TouchMode::default());
        let legacy = gtk::EventControllerLegacy::new();
        legacy.set_propagation_phase(gtk::PropagationPhase::Capture);
        let window = self.window.clone();
        legacy.connect_event(move |_, event| {
            if mode.borrow_mut().feed(input_event(event)) {
                if mode.borrow().is_touch() {
                    window.add_css_class("touch-input");
                } else {
                    window.remove_css_class("touch-input");
                }
            }
            glib::Propagation::Proceed
        });
        self.window.add_controller(legacy);
    }

    fn add_actions(self: &Rc<Self>) {
        let add = |name: &str, f: Box<dyn Fn()>| {
            let a = gio::SimpleAction::new(name, None);
            a.connect_activate(move |_, _| f());
            self.app.add_action(&a);
        };
        let ui = self.clone();
        add("import-vcf", Box::new(move || ui.import_dialog()));
        let ui = self.clone();
        add("export-vcf", Box::new(move || ui.export_dialog()));
        let ui = self.clone();
        add("blocked", Box::new(move || ui.show_blocked()));
        let ui = self.clone();
        add(
            "clear-log",
            Box::new(move || {
                let dialog = adw::AlertDialog::new(
                    Some("Clear call history?"),
                    Some("Every entry in Recents is deleted."),
                );
                dialog.add_responses(&[("cancel", "Cancel"), ("clear", "Clear")]);
                dialog.set_response_appearance("clear", adw::ResponseAppearance::Destructive);
                let ui2 = ui.clone();
                dialog.connect_response(None, move |_, r| {
                    if r == "clear" {
                        if let Some(log) = &ui2.log {
                            let _ = log.clear();
                        }
                        ui2.refresh_recents();
                    }
                });
                dialog.present(Some(&ui.window));
            }),
        );
    }

    fn tab_changed(self: &Rc<Self>) {
        let tab = self.views.visible_child_name().unwrap_or_default();
        let contacts = tab == "contacts";
        self.header_add.set_visible(contacts);
        if tab == "recents" {
            if let Some(log) = &self.log {
                let _ = log.mark_all_seen();
            }
            self.update_missed_badge();
            if let Some(p) = self.phone.borrow().clone() {
                if self.available.get() {
                    glib::spawn_future_local(async move {
                        let _ = p.mark_missed_seen().await;
                    });
                }
            }
        }
    }

    pub fn toast(&self, text: &str) {
        self.toasts.add_toast(adw::Toast::new(text));
    }

    pub fn set_available(&self, on: bool) {
        self.available.set(on);
        self.banner.set_revealed(!on);
        self.call_button.set_sensitive(on);
    }

    // ---- command lines -------------------------------------------------

    fn handle(self: &Rc<Self>, cli: Cli) {
        if let Some(path) = &cli.import {
            self.import_file(path, false);
        }
        if cli.contacts {
            self.views.set_visible_child_name("contacts");
        } else if cli.recents {
            self.views.set_visible_child_name("recents");
        } else if cli.favorites {
            self.views.set_visible_child_name("favorites");
        } else if cli.keypad {
            self.views.set_visible_child_name("keypad");
        }
        if let Some(n) = &cli.add {
            self.top.set_visible_child_name("main");
            self.views.set_visible_child_name("contacts");
            self.nav.pop_to_tag("root");
            self.edit_contact(None, Some(n.trim().to_string()));
        }
        if let Some(path) = cli.uri.as_deref().and_then(util::vcard_path) {
            // A .vcf opened from a file manager or a browser's downloads.
            self.import_file(&path, true);
        } else if let Some(uri) = &cli.uri {
            match util::parse_dial_uri(uri) {
                Some(n) => {
                    self.nav.pop_to_tag("root");
                    self.top.set_visible_child_name("main");
                    self.views.set_visible_child_name("keypad");
                    self.set_dial_text(&n);
                }
                None => self.toast("That link has no phone number"),
            }
        }
        if cli.incoming.is_some() || cli.in_call {
            let ui = self.clone();
            let want = cli.incoming.clone();
            glib::spawn_future_local(async move {
                let show = || {
                    if let Some(id) = &want {
                        if ui.calls.borrow().contains_key(id) {
                            *ui.shown.borrow_mut() = Some(id.clone());
                        }
                    }
                    ui.show_current();
                };
                // Asked for: also a page that was left, and without waiting
                // for the agent.
                for d in ui.doubts.borrow_mut().values_mut() {
                    d.left = false;
                }
                if !ui.calls.borrow().is_empty() {
                    show();
                }
                ui.sync_calls().await;
                show();
            });
        }
        self.window.present();
        if let Some(text) = cli.script {
            if let Ok(steps) = script::parse(&text) {
                glib::spawn_future_local(self.clone().run_script(steps));
            }
        }
    }

    // ---- the agent -----------------------------------------------------

    async fn connect(ui: Rc<Ui>) {
        let conn = match zbus::Connection::session().await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(error = %e, "no session bus");
                return;
            }
        };
        let phone = Phone1Proxy::builder(&conn)
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await;
        let messages = Messages1Proxy::builder(&conn)
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await;
        let (Ok(phone), Ok(messages)) = (phone, messages) else {
            tracing::warn!("cannot make the agent's proxies");
            return;
        };
        *ui.phone.borrow_mut() = Some(phone.clone());
        *ui.messages.borrow_mut() = Some(messages);

        // Signals first, so nothing is missed between the check and them.
        let u = ui.clone();
        let p = phone.clone();
        glib::spawn_future_local(async move {
            let Ok(mut s) = p.receive_incoming_call().await else {
                return;
            };
            while let Some(sig) = s.next().await {
                if let Ok(a) = sig.args() {
                    u.on_incoming(a.id, a.number, a.name);
                }
            }
        });
        let u = ui.clone();
        let p = phone.clone();
        glib::spawn_future_local(async move {
            let Ok(mut s) = p.receive_call_state_changed().await else {
                return;
            };
            while let Some(sig) = s.next().await {
                if let Ok(a) = sig.args() {
                    u.on_call_state(a.call);
                }
            }
        });
        // Mute and the route can change from elsewhere too (the shell's
        // lock-screen call card): follow the agent's properties.
        let u = ui.clone();
        let c = conn.clone();
        glib::spawn_future_local(async move {
            let props = async {
                zbus::fdo::PropertiesProxy::builder(&c)
                    .destination(omatel_api::PHONE_NAME)?
                    .path(omatel_api::PHONE_PATH)?
                    .build()
                    .await
            };
            let Ok(props) = props.await else { return };
            let Ok(mut s) = props.receive_properties_changed().await else {
                return;
            };
            while let Some(sig) = s.next().await {
                let Ok(a) = sig.args() else { continue };
                if a.interface_name().as_str() != "org.omamobile.Phone1" {
                    continue;
                }
                let changed = a.changed_properties();
                if let Some(m) = changed.get("Muted").and_then(|v| bool::try_from(v).ok()) {
                    u.show_muted(m);
                }
                if let Some(r) = changed.get("Route").and_then(|v| <&str>::try_from(v).ok()) {
                    u.show_speaker(r == "speaker");
                }
            }
        });
        let u = ui.clone();
        let p = phone.clone();
        glib::spawn_future_local(async move {
            let Ok(mut s) = p.receive_call_log_changed().await else {
                return;
            };
            while s.next().await.is_some() {
                u.refresh_recents();
                u.refresh_favorites();
            }
        });
        let u = ui.clone();
        let p = phone.clone();
        glib::spawn_future_local(async move {
            let Ok(mut s) = p.inner().receive_owner_changed().await else {
                return;
            };
            while let Some(owner) = s.next().await {
                u.service_changed(owner.is_some()).await;
            }
        });

        let has = activate_service(&conn).await;
        ui.service_changed(has).await;
    }

    async fn service_changed(self: &Rc<Self>, up: bool) {
        tracing::info!(up, "phone service");
        self.set_available(up);
        if !up {
            // Calls can outlive the agent.
            let live = |c: &&CallInfo| !c.is_ended() && !self.fake.get();
            let ids: Vec<String> = self
                .calls
                .borrow()
                .values()
                .filter(live)
                .map(|c| c.id.clone())
                .collect();
            for id in ids {
                self.follow_doubt(id, false, Duration::ZERO);
            }
            return;
        }
        let phone = self.phone.borrow().clone();
        if let Some(p) = phone {
            if let Ok(list) = p.emergency_numbers().await {
                *self.emergency_numbers.borrow_mut() = list;
            }
        }
        self.sync_calls().await;
        if self.shown.borrow().is_some() || !self.calls.borrow().is_empty() {
            self.show_current();
        }
    }

    /// Fetch the calls in progress from the agent.
    async fn sync_calls(self: &Rc<Self>) {
        let phone = self.phone.borrow().clone();
        let Some(p) = phone else {
            return;
        };
        let asked = self.next_turn();
        if let Ok(mut list) = p.list_calls().await {
            list.retain(|c| self.is_news(&c.id, asked));
            let missing: Vec<String> = {
                let mut calls = self.calls.borrow_mut();
                calls.retain(|_, c| !c.is_ended());
                for c in list.iter().filter(|c| !c.is_ended()) {
                    calls.insert(c.id.clone(), c.clone());
                }
                let known = |id: &&String| list.iter().any(|c| c.id == **id);
                let gone = |id: &&String| !known(id) && self.is_news(id, asked);
                calls.keys().filter(gone).cloned().collect()
            };
            for c in list.iter().filter(|c| !c.is_ended()) {
                self.heard_of(&c.id, asked);
            }
            // An agent that has just started lists no call yet: a call
            // missing here has not ended for that.
            if !self.fake.get() {
                for id in missing {
                    self.heard.borrow_mut().insert(id.clone(), asked);
                    self.follow_doubt(id, false, Duration::ZERO);
                }
            }
        }
    }

    fn on_incoming(self: &Rc<Self>, id: String, number: String, name: String) {
        tracing::info!("incoming call");
        let info = CallInfo {
            id: id.clone(),
            number,
            name,
            direction: "incoming".into(),
            state: "ringing-in".into(),
            started_ms: omatel_store::now_ms(),
            answered_ms: 0,
        };
        self.heard_of(&id, self.next_turn());
        self.calls.borrow_mut().insert(id.clone(), info);
        *self.shown.borrow_mut() = Some(id);
        self.show_current();
        self.window.present();
    }

    pub fn on_call_state(self: &Rc<Self>, info: CallInfo) {
        tracing::info!(state = %info.state, "call state");
        let id = info.id.clone();
        let ended = info.is_ended();
        let first = !self.calls.borrow().contains_key(&id);
        self.heard_of(&id, self.next_turn());
        if ended {
            self.doubts.borrow_mut().remove(&id);
        }
        self.calls.borrow_mut().insert(id.clone(), info.clone());
        let shown = self.shown.borrow().clone();
        if ended {
            if shown.as_deref() == Some(id.as_str()) {
                self.fill_call_page(&info);
                if self.top.visible_child_name().as_deref() == Some("incoming") {
                    self.top.set_visible_child_name("call");
                }
                let ui = self.clone();
                glib::timeout_add_local_once(Duration::from_millis(1500), move || {
                    ui.calls.borrow_mut().remove(&id);
                    if ui.shown.borrow().as_deref() == Some(id.as_str()) {
                        *ui.shown.borrow_mut() = None;
                        ui.show_current();
                    }
                });
            } else {
                self.calls.borrow_mut().remove(&id);
            }
            self.refresh_recents();
            return;
        }
        if shown.is_none()
            || shown.as_deref() == Some(id.as_str())
            || (first && info.is_ringing_in())
        {
            *self.shown.borrow_mut() = Some(id);
            self.show_current();
        }
    }

    /// Show the page for the shown call, or the next live call, or the
    /// tabs when there is none.
    pub fn show_current(self: &Rc<Self>) {
        let mut shown = self.shown.borrow().clone();
        let left = |c: &CallInfo| self.doubts.borrow().get(&c.id).is_some_and(|d| d.left);
        let live = |c: &CallInfo| !c.is_ended() && !left(c);
        if shown
            .as_ref()
            .is_none_or(|id| !self.calls.borrow().get(id).is_some_and(live))
        {
            // Prefer a ringing call, then any other.
            let calls = self.calls.borrow();
            shown = calls
                .values()
                .find(|c| c.is_ringing_in() && live(c))
                .or_else(|| calls.values().find(|c| live(c)))
                .map(|c| c.id.clone());
        }
        *self.shown.borrow_mut() = shown.clone();
        let info = shown.and_then(|id| self.calls.borrow().get(&id).cloned());
        match info {
            None => self.top.set_visible_child_name("main"),
            Some(c) if c.is_ringing_in() => {
                self.fill_incoming_page(&c);
                self.top.set_visible_child_name("incoming");
            }
            Some(c) => {
                self.fill_call_page(&c);
                self.top.set_visible_child_name("call");
            }
        }
    }

    fn shown_call(&self) -> Option<CallInfo> {
        let id = self.shown.borrow().clone()?;
        self.calls.borrow().get(&id).cloned()
    }

    fn tick(&self) {
        if let Some(c) = self.shown_call() {
            if self.doubts.borrow().contains_key(&c.id) {
                // What the page says also depends on the time.
                self.fill_call_page(&c);
            } else if c.state == "active" {
                self.call
                    .status
                    .set_text(&util::call_status("active", Some(talked_secs(&c))));
            }
        }
    }

    // ---- dialling --------------------------------------------------------

    /// Place a call, unless it's an emergency number (not supported yet:
    /// the warning page instead, and the agent is never asked).
    pub fn dial(self: &Rc<Self>, raw: &str) {
        let mut n = number::sanitize_dial_string(raw);
        if n.is_empty() {
            // As on Android: the call button on an empty dialpad brings
            // back the last number dialled.
            if let Some(last) = self.last_dialled() {
                self.set_dial_text(&last);
            }
            return;
        }
        if number::is_emergency(&n, &self.emergency_numbers.borrow()) {
            self.show_emergency();
            return;
        }
        if !self.available.get() {
            self.toast("Phone service isn't running");
            return;
        }
        let Some(phone) = self.phone.borrow().clone() else {
            return;
        };
        let ui = self.clone();
        n = n.trim().to_string();
        glib::spawn_future_local(async move {
            match phone.dial(&n).await {
                Ok(id) => {
                    let info = CallInfo {
                        id: id.clone(),
                        number: n.clone(),
                        name: ui.book.borrow().name_for(&n).unwrap_or_default(),
                        direction: "outgoing".into(),
                        state: "dialing".into(),
                        started_ms: omatel_store::now_ms(),
                        answered_ms: 0,
                    };
                    ui.calls.borrow_mut().entry(id.clone()).or_insert(info);
                    *ui.shown.borrow_mut() = Some(id);
                    ui.set_dial_text("");
                    ui.show_current();
                }
                Err(zbus::Error::MethodError(name, msg, _))
                    if name.as_str() == omatel_api::errors::EMERGENCY_UNSUPPORTED =>
                {
                    let _ = msg;
                    ui.show_emergency();
                }
                Err(zbus::Error::MethodError(_, msg, _)) => {
                    ui.toast(&format!(
                        "Couldn't call: {}",
                        msg.unwrap_or_else(|| "unknown error".into())
                    ));
                }
                Err(e) => {
                    tracing::warn!(error = %e, "dial failed");
                    ui.toast("Couldn't call");
                }
            }
        });
    }

    fn last_dialled(&self) -> Option<String> {
        let log = self.log.as_ref()?;
        log.recent(50)
            .ok()?
            .into_iter()
            .find(|c| c.direction == omatel_store::CallDirection::Out)
            .map(|c| c.raw_number)
    }

    /// Open a conversation in Messages with this number.
    pub fn message(self: &Rc<Self>, raw: &str) {
        let n = raw.to_string();
        let proxy = self.messages.borrow().clone();
        let ui = self.clone();
        glib::spawn_future_local(async move {
            if let Some(m) = proxy {
                if m.open_conversation(&n).await.is_ok() {
                    return;
                }
            }
            let uri = format!("sms:{}", number::sanitize_dial_string(&n));
            if let Err(e) = std::process::Command::new("omamessages").arg(uri).spawn() {
                tracing::warn!(error = %e, "cannot start omamessages");
                ui.toast("Messages isn't installed");
            }
        });
    }

    // ---- the emergency page -----------------------------------------------

    fn build_emergency_page(self: &Rc<Self>) {
        let b = &self.emergency;
        b.set_valign(gtk::Align::Center);
        b.set_margin_start(24);
        b.set_margin_end(24);
        let icon = gtk::Image::from_icon_name("dialog-warning-symbolic");
        icon.set_pixel_size(96);
        icon.add_css_class("warning");
        let title = gtk::Label::builder()
            .label("This phone can't call emergency services yet")
            .wrap(true)
            .justify(gtk::Justification::Center)
            .css_classes(["emergency-title"])
            .build();
        let text = gtk::Label::builder()
            .label(omatel_api::EMERGENCY_WARNING)
            .wrap(true)
            .justify(gtk::Justification::Center)
            .build();
        let more = gtk::Label::builder()
            .label("The call was not placed. Use another phone to reach emergency services.")
            .wrap(true)
            .justify(gtk::Justification::Center)
            .css_classes(["dim-label"])
            .build();
        let close = gtk::Button::builder()
            .label("Close")
            .css_classes(["pill", "suggested-action"])
            .halign(gtk::Align::Center)
            .margin_top(12)
            .height_request(56)
            .width_request(200)
            .build();
        b.append(&icon);
        b.append(&title);
        b.append(&text);
        b.append(&more);
        b.append(&close);
        let ui = self.clone();
        close.connect_clicked(move |_| {
            ui.set_dial_text("");
            ui.show_current();
        });
    }

    pub fn show_emergency(&self) {
        tracing::info!("emergency number dialled: warning shown, nothing placed");
        self.top.set_visible_child_name("emergency");
        self.window.present();
    }

    // ---- the call page -------------------------------------------------------

    fn wire_call_page(self: &Rc<Self>) {
        let ui = self.clone();
        self.call.mute.connect_toggled(move |b| {
            if ui.updating.get() {
                return;
            }
            let on = b.is_active();
            b.set_icon_name(if on {
                "microphone-disabled-symbolic"
            } else {
                "microphone-sensitivity-high-symbolic"
            });
            if let Some(p) = ui.agent_call() {
                glib::spawn_future_local(async move {
                    if let Err(e) = p.set_mute(on).await {
                        tracing::warn!(error = %e, "mute failed");
                    }
                });
            }
        });
        let ui = self.clone();
        self.call.speaker.connect_toggled(move |b| {
            if ui.updating.get() {
                return;
            }
            let route = if b.is_active() { "speaker" } else { "earpiece" };
            if let Some(p) = ui.agent_call() {
                let ui2 = ui.clone();
                glib::spawn_future_local(async move {
                    if let Err(e) = p.set_route(route).await {
                        tracing::warn!(error = %e, "route failed");
                    }
                    let routing = p.audio_routing().await.unwrap_or(false);
                    ui2.call.route_note.set_visible(!routing);
                });
            }
        });
        let ui = self.clone();
        self.call.keypad.connect_toggled(move |b| {
            ui.call.dtmf.set_reveal_child(b.is_active());
        });
        let ui = self.clone();
        self.call.hangup.connect_clicked(move |_| ui.hang_up());
        let ui = self.clone();
        self.call.leave.connect_clicked(move |_| ui.leave());
        // The in-call dialpad sends touch tones.
        let ui = self.clone();
        let pad = build_dialpad(Rc::new(move |d| ui.send_dtmf(d)), false);
        if let Some(b) = self.call.dtmf.child().and_downcast::<gtk::Box>() {
            b.append(&pad);
        }
    }

    /// Show the microphone as muted or not, without asking the agent again.
    fn show_muted(&self, on: bool) {
        self.updating.set(true);
        self.call.mute.set_active(on);
        self.call.mute.set_icon_name(if on {
            "microphone-disabled-symbolic"
        } else {
            "microphone-sensitivity-high-symbolic"
        });
        self.updating.set(false);
    }

    fn show_speaker(&self, on: bool) {
        self.updating.set(true);
        self.call.speaker.set_active(on);
        self.updating.set(false);
    }

    /// The proxy for a request about the shown call, unless it's a fake.
    fn agent_call(&self) -> Option<Phone1Proxy<'static>> {
        if self.fake.get() {
            return None;
        }
        self.phone.borrow().clone()
    }

    fn send_dtmf(self: &Rc<Self>, d: char) {
        let mut text = self.call.dtmf_digits.text().to_string();
        text.push(d);
        self.call.dtmf_digits.set_text(&text);
        let (Some(c), Some(p)) = (self.shown_call(), self.agent_call()) else {
            return;
        };
        glib::spawn_future_local(async move {
            if let Err(e) = p.send_dtmf(&c.id, &d.to_string()).await {
                tracing::warn!(error = %e, "touch tone failed");
            }
        });
    }

    fn hang_up(self: &Rc<Self>) {
        let Some(c) = self.shown_call() else {
            self.show_current();
            return;
        };
        let Some(p) = self.agent_call() else {
            if self.fake.get() {
                let mut ended = c;
                ended.state = "terminated".into();
                self.on_call_state(ended);
            } else {
                self.follow_doubt(c.id, true, Duration::ZERO);
            }
            return;
        };
        let now = Instant::now();
        let mut doubt = self.doubts.borrow().get(&c.id).cloned().unwrap_or_default();
        doubt.hung_up = true;
        let number = self.next_turn();
        if doubt.tried().is_none_or(|t| t >= util::HANG_UP_IN) {
            doubt.trying = Some((now, number));
        }
        self.doubts.borrow_mut().insert(c.id.clone(), doubt);
        // Unless there is an answer before.
        self.follow_doubt(c.id.clone(), true, util::SLOW_AFTER);
        let ui = self.clone();
        glib::spawn_future_local(async move {
            let answer = p.hangup(&c.id).await;
            let wait = {
                let mut doubts = ui.doubts.borrow_mut();
                let Some(d) = doubts.get_mut(&c.id) else {
                    return;
                };
                match answer {
                    // The end itself comes as a change of state. If none
                    // comes, look for the call.
                    Ok(()) => {
                        d.trying.get_or_insert((now, number));
                        LOOK_AGAIN
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "hangup failed");
                        d.trying = d.trying.filter(|(_, first)| *first != number);
                        Duration::ZERO
                    }
                }
            };
            ui.show_doubt(&c.id);
            ui.follow_doubt(c.id, true, wait);
        });
    }

    fn next_turn(&self) -> u64 {
        self.doubt_turn.set(self.doubt_turn.get() + 1);
        self.doubt_turn.get()
    }

    /// Look for this call after `wait`, instead of any look so far. What
    /// was known stays on the page until an answer replaces it.
    fn follow_doubt(self: &Rc<Self>, id: String, hung_up: bool, wait: Duration) {
        let turn = self.next_turn();
        {
            let mut doubts = self.doubts.borrow_mut();
            let d = doubts.entry(id.clone()).or_default();
            d.turn = turn;
            d.hung_up |= hung_up;
        }
        let ui = self.clone();
        glib::spawn_future_local(async move {
            if !wait.is_zero() {
                glib::timeout_future(wait).await;
            }
            ui.settle(&id, turn).await;
        });
    }

    /// Whether an answer to a question asked at this turn says something
    /// new about the call.
    fn is_news(&self, id: &str, asked: u64) -> bool {
        self.heard.borrow().get(id).is_none_or(|h| *h < asked)
    }

    /// The agent has spoken of this call: unless it has ended, it goes on,
    /// and its page can't be left any more.
    fn heard_of(&self, id: &str, turn: u64) {
        self.heard.borrow_mut().insert(id.to_string(), turn);
        if let Some(d) = self.doubts.borrow_mut().get_mut(id) {
            d.left = false;
            d.end = Some(End::GoesOn);
        }
    }

    /// Ask the agent until it is clear whether the call goes on. No answer
    /// is not an end: the page and its button stay up until then.
    async fn settle(self: &Rc<Self>, id: &str, turn: u64) {
        let doubt = || {
            let d = self.doubts.borrow().get(id).cloned();
            d.filter(|d| d.turn == turn)
        };
        // The turn of the last look, if that missed the call.
        let mut missing = None;
        while doubt().is_some() {
            let asked = self.next_turn();
            let (mut seen, now) = self.look_for(id).await;
            let call = self.calls.borrow().get(id).cloned();
            let Some(call) = call.filter(|c| !c.is_ended()) else {
                return;
            };
            let heard = self.heard.borrow().get(id).copied();
            if !self.is_news(id, asked) {
                // The agent has said since that the call goes on.
                seen = Seen::There;
            } else if let Some(now) = now {
                let other_page = now.is_ringing_in() != call.is_ringing_in();
                self.calls.borrow_mut().insert(id.to_string(), now);
                self.heard_of(id, asked);
                let shown = self.shown.borrow().clone();
                if shown.is_none() || (shown.as_deref() == Some(id) && other_page) {
                    self.show_current();
                }
                self.show_doubt(id);
            } else if seen == Seen::Missing {
                self.heard.borrow_mut().insert(id.to_string(), asked);
            }
            // Only now: what the agent said counts also if there is a
            // newer look.
            let Some(d) = doubt() else {
                return;
            };
            let end = util::end_of_call(seen, missing.is_some() && missing == heard);
            tracing::info!(?end, "looked for the call");
            if end == End::Ended {
                let mut ended = call;
                ended.state = "terminated".into();
                self.on_call_state(ended);
                return;
            }
            if let Some(d) = self.doubts.borrow_mut().get_mut(id) {
                d.end = Some(end);
            }
            let done = end == End::GoesOn && d.tried().is_none_or(|t| t >= util::HANG_UP_IN);
            if done {
                // Worth a word only after a try to hang up.
                self.doubts.borrow_mut().retain(|i, d| i != id || d.hung_up);
            }
            self.show_doubt(id);
            if done {
                return;
            }
            missing = (seen == Seen::Missing).then_some(asked);
            glib::timeout_future(LOOK_AGAIN).await;
        }
    }

    /// The call as the agent lists it, if it does.
    async fn look_for(&self, id: &str) -> (Seen, Option<CallInfo>) {
        let Some(p) = self.agent_call() else {
            return (Seen::NoAnswer, None);
        };
        let look = async {
            let calls = p.list_calls().await?;
            let call = calls.into_iter().find(|c| c.id == id && !c.is_ended());
            if call.is_some() {
                return Ok((Seen::There, call));
            }
            // Without a modem the agent knows of no call either way.
            let seen = match p.modem_state().await?.as_str() {
                "no-modem" => Seen::NoAnswer,
                _ => Seen::Missing,
            };
            Ok((seen, None))
        };
        match glib::future_with_timeout(ANSWER_IN, look).await {
            Ok(Ok(seen)) => seen,
            Ok(Err::<_, zbus::Error>(e)) => {
                tracing::warn!(error = %e, "cannot ask for the calls");
                (Seen::NoAnswer, None)
            }
            Err(_) => (Seen::NoAnswer, None),
        }
    }

    /// Leave the page of a call nobody can tell about. It is still looked
    /// for.
    fn leave(self: &Rc<Self>) {
        let Some(c) = self.shown_call() else {
            return;
        };
        if self.end_of(&c) != Some(End::Unknown) {
            return;
        }
        tracing::info!("left the page of a call in doubt");
        if let Some(d) = self.doubts.borrow_mut().get_mut(&c.id) {
            d.left = true;
        }
        self.show_current();
    }

    /// What the page says about a call in doubt.
    fn end_of(&self, c: &CallInfo) -> Option<End> {
        let doubts = self.doubts.borrow();
        let d = doubts.get(&c.id)?;
        util::end_to_show(d.end, d.hung_up, d.tried())
    }

    fn show_doubt(&self, id: &str) {
        if let Some(c) = self.shown_call().filter(|c| c.id == id) {
            self.fill_call_page(&c);
        }
    }

    fn fill_call_page(&self, c: &CallInfo) {
        let name = if c.name.is_empty() {
            self.book.borrow().name_for(&c.number)
        } else {
            Some(c.name.clone())
        };
        let shown_number = number::display(&c.number, &self.region);
        match &name {
            Some(n) => {
                self.call.name.set_text(n);
                self.call.number.set_text(&shown_number);
                self.call.number.set_visible(true);
            }
            None => {
                self.call.name.set_text(&shown_number);
                self.call.number.set_visible(false);
            }
        }
        self.call
            .avatar
            .set_text(Some(name.as_deref().unwrap_or("")));
        self.call.avatar.set_show_initials(name.is_some());
        let talked = (c.answered_ms > 0).then(|| talked_secs(c));
        self.call
            .status
            .set_text(&util::call_status(&c.state, talked));
        let live = !c.is_ended();
        let end = self.end_of(c).filter(|_| live);
        if end == Some(End::Unknown) {
            self.call.status.set_text("Call state unknown");
        }
        let note = util::hangup_note(end);
        self.call.hangup_note.set_text(note);
        self.call.hangup_note.set_visible(!note.is_empty());
        if end == Some(End::Waiting) {
            self.call.hangup_note.add_css_class("waiting");
        } else {
            self.call.hangup_note.remove_css_class("waiting");
        }
        let unknown = end == Some(End::Unknown);
        self.call.leave.set_visible(unknown);
        // A small screen has no room for the dialpad and this button.
        self.call.dtmf.set_visible(!unknown);
        self.call.hangup.set_sensitive(live);
        self.call.mute.set_sensitive(live);
        self.call.speaker.set_sensitive(live);
        self.call
            .keypad
            .set_sensitive(c.state == "active" && !unknown);
        if !live {
            self.updating.set(true);
            self.call.keypad.set_active(false);
            self.updating.set(false);
        }
    }

    fn wire_incoming_page(self: &Rc<Self>) {
        let ui = self.clone();
        let answer = find_button(&self.incoming.root, "answer");
        let decline = find_button(&self.incoming.root, "decline");
        let reply = find_button(&self.incoming.root, "reply");
        answer.connect_clicked(move |_| ui.answer());
        let ui = self.clone();
        decline.connect_clicked(move |_| ui.decline(None));
        let ui = self.clone();
        reply.connect_clicked(move |_| {
            let r = &ui.incoming.replies;
            r.set_reveal_child(!r.reveals_child());
        });
        for text in omatel_api::settings::Settings::load().quick_replies {
            let row = adw::ActionRow::builder()
                .title(text.as_str())
                .activatable(true)
                .build();
            let ui = self.clone();
            row.connect_activated(move |_| ui.decline(Some(text.clone())));
            self.incoming.replies_list.append(&row);
        }
    }

    fn fill_incoming_page(&self, c: &CallInfo) {
        let name = if c.name.is_empty() {
            self.book.borrow().name_for(&c.number)
        } else {
            Some(c.name.clone())
        };
        let shown_number = if c.number.is_empty() {
            "Unknown caller".to_string()
        } else {
            number::display(&c.number, &self.region)
        };
        match &name {
            Some(n) => {
                self.incoming.name.set_text(n);
                self.incoming.number.set_text(&shown_number);
                self.incoming.number.set_visible(true);
            }
            None => {
                self.incoming.name.set_text(&shown_number);
                self.incoming.number.set_visible(false);
            }
        }
        self.incoming
            .avatar
            .set_text(Some(name.as_deref().unwrap_or("")));
        self.incoming.avatar.set_show_initials(name.is_some());
        self.incoming.replies.set_reveal_child(false);
    }

    fn answer(self: &Rc<Self>) {
        let Some(c) = self.shown_call() else {
            return;
        };
        match self.agent_call() {
            Some(p) => {
                let ui = self.clone();
                glib::spawn_future_local(async move {
                    if let Err(e) = p.answer(&c.id).await {
                        tracing::warn!(error = %e, "answer failed");
                        ui.toast("Couldn't answer");
                    }
                });
            }
            None => {
                let mut a = c;
                a.state = "active".into();
                a.answered_ms = omatel_store::now_ms();
                self.on_call_state(a);
            }
        }
    }

    /// Decline the shown call, with a text message to the caller.
    fn decline(self: &Rc<Self>, reply: Option<String>) {
        let Some(c) = self.shown_call() else {
            return;
        };
        if let (Some(text), Some(m)) = (reply, self.messages.borrow().clone()) {
            if !self.fake.get() && !c.number.is_empty() {
                let n = c.number.clone();
                let ui = self.clone();
                glib::spawn_future_local(async move {
                    match m.send(&n, &text).await {
                        Ok(_) => ui.toast("Message sent"),
                        Err(e) => {
                            tracing::warn!(error = %e, "quick reply failed");
                            ui.toast("Couldn't send the message");
                        }
                    }
                });
            }
        }
        match self.agent_call() {
            Some(p) => {
                glib::spawn_future_local(async move {
                    if let Err(e) = p.decline(&c.id).await {
                        tracing::warn!(error = %e, "decline failed");
                    }
                });
                // With no agent nothing else would close the page.
                self.leave();
            }
            None => {
                let mut d = c;
                d.state = "terminated".into();
                self.on_call_state(d);
            }
        }
    }

    // ---- contacts on disk ------------------------------------------------------

    /// Watch the address book's directories (the root and each book, as
    /// the book lists them); reload after a burst settles, and watch any
    /// book created since.
    fn watch_contacts(self: &Rc<Self>) {
        let dirs = self.book.borrow().watch_dirs();
        let mut monitors = self.monitors.borrow_mut();
        monitors.retain(|d, m| {
            let keep = dirs.contains(d);
            if !keep {
                m.cancel();
            }
            keep
        });
        for d in dirs {
            if monitors.contains_key(&d) {
                continue;
            }
            let Ok(m) = gio::File::for_path(&d)
                .monitor_directory(gio::FileMonitorFlags::WATCH_MOVES, gio::Cancellable::NONE)
            else {
                continue;
            };
            let ui = Rc::downgrade(self);
            m.connect_changed(move |_, _, _, _| {
                let Some(ui) = ui.upgrade() else {
                    return;
                };
                if let Some(id) = ui.reload_pending.borrow_mut().take() {
                    id.remove();
                }
                let u = ui.clone();
                let id = glib::timeout_add_local_once(Duration::from_millis(300), move || {
                    u.reload_pending.borrow_mut().take();
                    if u.book.borrow_mut().reload_if_changed() {
                        u.refresh_contacts_everywhere();
                    }
                    u.watch_contacts();
                });
                *ui.reload_pending.borrow_mut() = Some(id);
            });
            monitors.insert(d, m);
        }
    }

    pub fn refresh_contacts_everywhere(self: &Rc<Self>) {
        self.refresh_all();
        self.update_suggestions();
    }

    pub fn refresh_all(self: &Rc<Self>) {
        self.refresh_favorites();
        self.refresh_recents();
        self.refresh_contacts();
    }

    /// Import a .vcf. With `confirm` (a file opened from a file manager
    /// or a browser), ask first, saying how many cards it holds.
    pub fn import_file(self: &Rc<Self>, path: &Path, confirm: bool) {
        let text = match std::fs::read(path) {
            Ok(bytes) => vcard::text_from_bytes(&bytes),
            Err(e) => {
                tracing::warn!(error = %e, "import file unreadable");
                self.toast("Couldn't read that file");
                return;
            }
        };
        let cards = vcard::count_cards(&text);
        if cards == 0 {
            self.toast("That file has no contacts");
            return;
        }
        if !confirm {
            self.import_text(&text);
            return;
        }
        let file = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let dialog = adw::AlertDialog::new(
            Some("Import contacts?"),
            Some(&format!(
                "{file} holds {cards} contact{}. Contacts already here are merged, not duplicated.",
                if cards == 1 { "" } else { "s" }
            )),
        );
        dialog.add_responses(&[("cancel", "Cancel"), ("import", "Import")]);
        dialog.set_response_appearance("import", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("import"));
        dialog.set_close_response("cancel");
        let ui = self.clone();
        dialog.connect_response(None, move |_, r| {
            if r == "import" {
                ui.import_text(&text);
            }
        });
        self.top.set_visible_child_name("main");
        self.views.set_visible_child_name("contacts");
        dialog.present(Some(&self.window));
    }

    fn import_text(self: &Rc<Self>, text: &str) {
        let r = self.book.borrow_mut().import(text);
        match r {
            Ok(r) => {
                self.toast(&import_summary(&r));
                self.refresh_contacts_everywhere();
                self.watch_contacts();
            }
            Err(omatel_contacts::Error::Conflict) => {
                tracing::warn!("import stopped: a contact changed elsewhere");
                self.book.borrow_mut().reload_if_changed();
                self.refresh_contacts_everywhere();
                self.toast("A contact changed elsewhere; import again to finish");
            }
            Err(e) => {
                tracing::warn!(error = %e, "import failed");
                self.toast("Couldn't import those contacts");
            }
        }
    }

    /// Where to get a .vcf, then the file chooser.
    fn import_dialog(self: &Rc<Self>) {
        let dialog = adw::AlertDialog::new(Some("Import from Google or Apple"), None);
        dialog.set_body(IMPORT_HELP);
        dialog.set_body_use_markup(true);
        dialog.add_responses(&[("cancel", "Cancel"), ("choose", "Choose file…")]);
        dialog.set_response_appearance("choose", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("choose"));
        dialog.set_close_response("cancel");
        let ui = self.clone();
        dialog.connect_response(None, move |_, r| {
            if r == "choose" {
                ui.choose_import_file();
            }
        });
        dialog.present(Some(&self.window));
    }

    fn choose_import_file(self: &Rc<Self>) {
        let filter = gtk::FileFilter::new();
        filter.set_name(Some("Contacts (.vcf)"));
        filter.add_pattern("*.vcf");
        filter.add_pattern("*.VCF");
        filter.add_mime_type("text/vcard");
        filter.add_mime_type("text/x-vcard");
        let filters = gio::ListStore::new::<gtk::FileFilter>();
        filters.append(&filter);
        let dialog = gtk::FileDialog::builder()
            .title("Import contacts")
            .filters(&filters)
            .build();
        let ui = self.clone();
        dialog.open(Some(&self.window), gio::Cancellable::NONE, move |r| {
            if let Ok(f) = r {
                if let Some(p) = f.path() {
                    ui.import_file(&p, false);
                }
            }
        });
    }

    fn export_dialog(self: &Rc<Self>) {
        let dialog = gtk::FileDialog::builder()
            .title("Export contacts")
            .initial_name("contacts.vcf")
            .build();
        let ui = self.clone();
        dialog.save(Some(&self.window), gio::Cancellable::NONE, move |r| {
            if let Ok(f) = r {
                if let Some(p) = f.path() {
                    let text = ui.book.borrow().export();
                    match std::fs::write(&p, text) {
                        Ok(()) => ui.toast("Contacts exported"),
                        Err(e) => {
                            tracing::warn!(error = %e, "export failed");
                            ui.toast("Couldn't write that file");
                        }
                    }
                }
            }
        });
    }

    // ---- the test script ---------------------------------------------------------

    async fn run_script(self: Rc<Self>, steps: Vec<Step>) {
        // Let the window map first.
        glib::timeout_future(Duration::from_millis(300)).await;
        for step in steps {
            tracing::info!(?step, "script");
            match step {
                Step::Wait(d) => glib::timeout_future(d).await,
                Step::Tab(t) => {
                    self.top.set_visible_child_name("main");
                    self.nav.pop_to_tag("root");
                    self.views.set_visible_child_name(&t);
                }
                Step::Type(digits) => {
                    self.views.set_visible_child_name("keypad");
                    for d in digits.chars() {
                        self.press_key(d);
                    }
                }
                Step::OpenContact(n) => {
                    let uid = self.contact_uids.borrow().get(n - 1).cloned();
                    match uid {
                        Some(u) => self.show_contact(&u),
                        None => tracing::warn!(n, "no such contact row"),
                    }
                }
                Step::EditContact => {
                    let uid = self.open_contact.borrow().clone();
                    self.edit_contact(uid, None);
                }
                Step::NewContact => self.edit_contact(None, None),
                Step::SaveContact => match self.save_contact.upgrade() {
                    Some(b) => b.emit_clicked(),
                    None => tracing::warn!("no contact page to save"),
                },
                Step::Back => {
                    self.nav.pop();
                }
                Step::Details(n) => {
                    let num = self.recent_numbers.borrow().get(n - 1).cloned();
                    match num {
                        Some(num) => self.show_details(&num),
                        None => tracing::warn!(n, "no such recents row"),
                    }
                }
                Step::FakeIncoming(num) => {
                    self.fake.set(true);
                    let name = self.book.borrow().name_for(&num).unwrap_or_default();
                    self.on_incoming("fake/1".into(), num, name);
                }
                Step::FakeCall(num, state) => {
                    self.fake.set(true);
                    if state != "ended" {
                        // A fresh call replaces whatever was shown.
                        self.calls.borrow_mut().clear();
                        *self.shown.borrow_mut() = None;
                    }
                    let now = omatel_store::now_ms();
                    let info = CallInfo {
                        id: "fake/2".into(),
                        name: self.book.borrow().name_for(&num).unwrap_or_default(),
                        number: num,
                        direction: "outgoing".into(),
                        state: match state.as_str() {
                            "ended" => "terminated".into(),
                            s => s.into(),
                        },
                        started_ms: now - 80_000,
                        answered_ms: if state == "dialing" { 0 } else { now - 75_000 },
                    };
                    self.on_call_state(info);
                }
                Step::TapHangUp => self.call.hangup.emit_clicked(),
                Step::TapLeave => self.call.leave.emit_clicked(),
                Step::Emergency => self.show_emergency(),
                Step::Shot(p) => {
                    if let Err(e) = self.shot_after_paint(p).await {
                        tracing::warn!(error = %e, "shot failed");
                    }
                }
                Step::Quit => {
                    self.app.quit();
                    return;
                }
            }
        }
    }

    /// Wait until the window has painted a frame (at most 500 ms), so its
    /// render nodes are fresh for a snapshot (as omacam does it).
    async fn shot_after_paint(self: &Rc<Self>, path: PathBuf) -> anyhow::Result<()> {
        let Some(clock) = self.window.frame_clock() else {
            return self.render_png(&path);
        };
        self.window.queue_draw();
        let (tx, rx) = async_channel::bounded::<anyhow::Result<()>>(2);
        let done = Rc::new(Cell::new(false));
        let (ui, p, t, d) = (Rc::downgrade(self), path.clone(), tx.clone(), done.clone());
        let id = clock.connect_after_paint(move |_| {
            if d.replace(true) {
                return;
            }
            if let Some(u) = ui.upgrade() {
                let _ = t.try_send(u.render_png(&p));
            }
        });
        let ui = Rc::downgrade(self);
        glib::timeout_add_local_once(Duration::from_millis(500), move || {
            if done.replace(true) {
                return;
            }
            if let Some(u) = ui.upgrade() {
                let _ = tx.try_send(u.render_png(&path));
            }
        });
        let result = rx
            .recv()
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("no result")));
        clock.disconnect(id);
        result
    }

    fn render_png(&self, path: &Path) -> anyhow::Result<()> {
        let content: gtk::Widget = self.window.clone().upcast();
        let (w, h) = (content.width() as f32, content.height() as f32);
        if w <= 0.0 || h <= 0.0 || !content.is_mapped() {
            anyhow::bail!("window not drawn");
        }
        let snapshot = gtk::Snapshot::new();
        gtk::WidgetPaintable::new(Some(&content)).snapshot(&snapshot, w as f64, h as f64);
        let node = snapshot
            .to_node()
            .ok_or_else(|| anyhow::anyhow!("nothing drawn"))?;
        let renderer = match self.window.renderer() {
            Some(r) => r,
            None => {
                let r = gtk::gsk::CairoRenderer::new();
                r.realize_for_display(&WidgetExt::display(&self.window))?;
                r.upcast()
            }
        };
        let bounds = gtk::graphene::Rect::new(0.0, 0.0, w, h);
        let texture = renderer.render_texture(node, Some(&bounds));
        texture.save_to_png(path)?;
        tracing::info!(path = %path.display(), "window saved");
        Ok(())
    }
}

/// Seconds talked so far.
fn talked_secs(c: &CallInfo) -> i64 {
    if c.answered_ms <= 0 {
        return 0;
    }
    (omatel_store::now_ms() - c.answered_ms) / 1000
}

fn find_button(root: &gtk::Box, name: &str) -> gtk::Button {
    let mut child = root.first_child();
    let mut stack = Vec::new();
    loop {
        while let Some(w) = child {
            if w.widget_name() == name {
                if let Ok(b) = w.clone().downcast::<gtk::Button>() {
                    return b;
                }
            }
            stack.push(w.clone());
            child = w.next_sibling();
        }
        match stack.pop() {
            Some(w) => child = w.first_child(),
            None => break,
        }
    }
    panic!("no button named {name}");
}

/// One dialpad key: the digit and its letters.
pub fn key_button(d: char) -> gtk::Button {
    let v = gtk::Box::new(gtk::Orientation::Vertical, 0);
    v.set_valign(gtk::Align::Center);
    let digit = gtk::Label::builder()
        .label(d.to_string())
        .css_classes(["digit"])
        .build();
    let letters = gtk::Label::builder()
        .label(match number::t9_letters(d) {
            "" => " ",
            l => l,
        })
        .css_classes(["letters"])
        .build();
    v.append(&digit);
    v.append(&letters);
    let b = gtk::Button::builder()
        .child(&v)
        .css_classes(["dialpad-key"])
        .build();
    b.update_property(&[gtk::accessible::Property::Label(&d.to_string())]);
    b
}

/// A 3x4 dialpad calling `on_digit`. With `plus_on_zero`, a long press
/// on 0 gives '+'.
pub fn build_dialpad(on_digit: Rc<dyn Fn(char)>, plus_on_zero: bool) -> gtk::Grid {
    let grid = gtk::Grid::builder()
        .row_spacing(10)
        .column_spacing(20)
        .halign(gtk::Align::Center)
        .row_homogeneous(true)
        .column_homogeneous(true)
        .build();
    for (i, d) in "123456789*0#".chars().enumerate() {
        let b = key_button(d);
        let long = Rc::new(Cell::new(false));
        if d == '0' && plus_on_zero {
            let g = gtk::GestureLongPress::new();
            g.set_propagation_phase(gtk::PropagationPhase::Capture);
            let f = on_digit.clone();
            let l = long.clone();
            g.connect_pressed(move |_, _, _| {
                l.set(true);
                f('+');
            });
            b.add_controller(g);
        }
        let f = on_digit.clone();
        b.connect_clicked(move |_| {
            if long.replace(false) {
                return;
            }
            f(d);
        });
        grid.attach(&b, (i % 3) as i32, (i / 3) as i32, 1, 1);
    }
    grid
}

fn round_toggle(icon: &str, label: &str) -> (gtk::Box, gtk::ToggleButton) {
    let b = gtk::ToggleButton::builder()
        .icon_name(icon)
        .css_classes(["incall-toggle"])
        .tooltip_text(label)
        .halign(gtk::Align::Center)
        .build();
    let l = gtk::Label::builder()
        .label(label)
        .css_classes(["incall-label"])
        .build();
    let v = gtk::Box::new(gtk::Orientation::Vertical, 6);
    v.append(&b);
    v.append(&l);
    (v, b)
}

fn build_call_page() -> CallPage {
    let root = gtk::Box::new(gtk::Orientation::Vertical, 12);
    root.add_css_class("incall-page");
    let avatar = adw::Avatar::new(96, None, false);
    avatar.set_margin_top(32);
    let name = gtk::Label::builder()
        .css_classes(["caller-name"])
        .wrap(true)
        .justify(gtk::Justification::Center)
        .build();
    let number = gtk::Label::builder().css_classes(["caller-number"]).build();
    let status = gtk::Label::builder().css_classes(["call-status"]).build();
    let spacer = gtk::Box::new(gtk::Orientation::Vertical, 0);
    spacer.set_vexpand(true);
    let dtmf_digits = gtk::Label::builder()
        .css_classes(["dtmf-digits"])
        .ellipsize(gtk::pango::EllipsizeMode::Start)
        .build();
    let dtmf_box = gtk::Box::new(gtk::Orientation::Vertical, 8);
    dtmf_box.append(&dtmf_digits);
    let dtmf = gtk::Revealer::builder()
        .child(&dtmf_box)
        .transition_type(gtk::RevealerTransitionType::SlideUp)
        .build();
    let (mute_box, mute) = round_toggle("microphone-sensitivity-high-symbolic", "Mute");
    let (speaker_box, speaker) = round_toggle("audio-volume-high-symbolic", "Speaker");
    let (keypad_box, keypad) = round_toggle("input-dialpad-symbolic", "Keypad");
    let row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(32)
        .halign(gtk::Align::Center)
        .homogeneous(true)
        .build();
    row.append(&mute_box);
    row.append(&speaker_box);
    row.append(&keypad_box);
    let route_note = gtk::Label::builder()
        .label("Audio routing arrives with call audio support")
        .css_classes(["route-note"])
        .visible(false)
        .wrap(true)
        .justify(gtk::Justification::Center)
        .build();
    let hangup_note = gtk::Label::builder()
        .css_classes(["hang-up-note"])
        .accessible_role(gtk::AccessibleRole::Alert)
        .visible(false)
        .wrap(true)
        .justify(gtk::Justification::Center)
        .build();
    let leave = gtk::Button::builder()
        .label("Leave this page")
        .css_classes(["pill"])
        .visible(false)
        .halign(gtk::Align::Center)
        .build();
    let hangup = gtk::Button::builder()
        .icon_name("call-stop-symbolic")
        .css_classes(["hangup-button"])
        .tooltip_text("Hang up")
        .halign(gtk::Align::Center)
        .margin_top(16)
        .margin_bottom(16)
        .build();
    for w in [
        avatar.upcast_ref::<gtk::Widget>(),
        name.upcast_ref(),
        number.upcast_ref(),
        status.upcast_ref(),
        spacer.upcast_ref(),
        dtmf.upcast_ref(),
        row.upcast_ref(),
        route_note.upcast_ref(),
        hangup_note.upcast_ref(),
        leave.upcast_ref(),
        hangup.upcast_ref(),
    ] {
        root.append(w);
    }
    CallPage {
        root,
        avatar,
        name,
        number,
        status,
        mute,
        speaker,
        keypad,
        dtmf,
        dtmf_digits,
        route_note,
        hangup_note,
        hangup,
        leave,
    }
}

fn build_incoming_page() -> IncomingPage {
    let root = gtk::Box::new(gtk::Orientation::Vertical, 12);
    root.add_css_class("incoming-page");
    let label = gtk::Label::builder()
        .label("Incoming call")
        .css_classes(["call-status"])
        .margin_top(24)
        .build();
    let avatar = adw::Avatar::new(96, None, false);
    avatar.set_margin_top(16);
    let name = gtk::Label::builder()
        .css_classes(["caller-name"])
        .wrap(true)
        .justify(gtk::Justification::Center)
        .build();
    let number = gtk::Label::builder().css_classes(["caller-number"]).build();
    let spacer = gtk::Box::new(gtk::Orientation::Vertical, 0);
    spacer.set_vexpand(true);
    let replies_list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .build();
    let replies = gtk::Revealer::builder()
        .child(&replies_list)
        .transition_type(gtk::RevealerTransitionType::SlideUp)
        .build();
    let reply = gtk::Button::builder()
        .label("Reply with message")
        .css_classes(["pill"])
        .halign(gtk::Align::Center)
        .height_request(48)
        .name("reply")
        .build();
    let buttons = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(96)
        .halign(gtk::Align::Center)
        .margin_top(12)
        .margin_bottom(24)
        .build();
    let col = |b: &gtk::Button, text: &str| {
        let v = gtk::Box::new(gtk::Orientation::Vertical, 6);
        v.append(b);
        v.append(
            &gtk::Label::builder()
                .label(text)
                .css_classes(["incall-label"])
                .build(),
        );
        v
    };
    let decline = gtk::Button::builder()
        .icon_name("call-stop-symbolic")
        .css_classes(["hangup-button"])
        .tooltip_text("Decline")
        .name("decline")
        .build();
    let answer = gtk::Button::builder()
        .icon_name("call-start-symbolic")
        .css_classes(["call-button"])
        .tooltip_text("Answer")
        .name("answer")
        .build();
    buttons.append(&col(&decline, "Decline"));
    buttons.append(&col(&answer, "Answer"));
    for w in [
        label.upcast_ref::<gtk::Widget>(),
        avatar.upcast_ref(),
        name.upcast_ref(),
        number.upcast_ref(),
        spacer.upcast_ref(),
        replies.upcast_ref(),
        reply.upcast_ref(),
        buttons.upcast_ref(),
    ] {
        root.append(w);
    }
    IncomingPage {
        root,
        avatar,
        name,
        number,
        replies,
        replies_list,
    }
}

/// "3 added, 1 merged, 2 skipped", leaving out what didn't happen.
pub fn import_summary(r: &ImportReport) -> String {
    let parts: Vec<String> = [
        (r.added, "added"),
        (r.merged, "merged"),
        (r.skipped, "skipped"),
    ]
    .iter()
    .filter(|(n, _)| *n > 0)
    .map(|(n, what)| format!("{n} {what}"))
    .collect();
    if parts.is_empty() {
        "No contacts imported".into()
    } else {
        format!("Contacts: {}", parts.join(", "))
    }
}

/// A GDK event reduced to what `util::TouchMode` needs.
fn input_event(event: &gtk::gdk::Event) -> util::InputEvent {
    use gtk::gdk::{EventType, InputSource};
    use util::InputEvent;
    let touchscreen = event
        .device()
        .is_some_and(|d| d.source() == InputSource::Touchscreen);
    let pos = event.position();
    match event.event_type() {
        EventType::TouchBegin
        | EventType::TouchUpdate
        | EventType::TouchEnd
        | EventType::TouchCancel => InputEvent::Touch,
        EventType::MotionNotify | EventType::ButtonPress | EventType::EnterNotify
            if touchscreen || event.is_pointer_emulated() =>
        {
            InputEvent::Touch
        }
        EventType::EnterNotify => match pos {
            Some((x, y)) => InputEvent::PointerEnter(x, y),
            None => InputEvent::Other,
        },
        EventType::MotionNotify => match pos {
            Some((x, y)) => InputEvent::PointerMotion(x, y),
            None => InputEvent::Other,
        },
        EventType::ButtonPress => InputEvent::PointerPress,
        _ => InputEvent::Other,
    }
}

/// Tapping a tab doesn't move keyboard focus to it. Otherwise the tab keeps
/// focus while the user types, and key events from the on-screen keyboard
/// turn on :focus-visible, which draws the focus ring on it. The tabs stay
/// focusable, so Tab and the arrow keys on a hardware keyboard still reach
/// them. libadwaita's switcher buttons are private, so this walks the
/// bar's widget tree for buttons (public GtkWidget API only); a libadwaita
/// that builds the bar differently just keeps its default.
fn tabs_keep_focus_off_click(bar: &adw::ViewSwitcherBar) {
    fn walk(w: &gtk::Widget) -> usize {
        let mut n = 0;
        if w.is::<gtk::Button>() {
            w.set_focus_on_click(false);
            n += 1;
        }
        let mut child = w.first_child();
        while let Some(c) = child {
            n += walk(&c);
            child = c.next_sibling();
        }
        n
    }
    let buttons = walk(bar.upcast_ref());
    tracing::debug!(buttons, "tab buttons set not to take focus on click");
}

/// Ask the session bus to activate the Phone agent, then say whether its name
/// has an owner.
///
/// The agent is D-Bus activatable (`SystemdService=omatel-agent.service`), so
/// a user session where its unit was never enabled still gets it on demand:
/// `StartServiceByName` starts the unit, which is what the agent's own
/// activation file promises. Without this, a fresh install opened the app to
/// "Phone service isn't running" although nothing was wrong beyond the unit
/// being inactive. The banner stays for the real failure: the name still has no
/// owner after activation was asked for, or activation itself failed.
async fn activate_service(conn: &zbus::Connection) -> bool {
    let Ok(dbus) = zbus::fdo::DBusProxy::new(conn).await else {
        return false;
    };
    let Ok(name) = zbus::names::WellKnownName::try_from(omatel_api::PHONE_NAME) else {
        return false;
    };
    match dbus.start_service_by_name(name.as_ref(), 0).await {
        Ok(reply) => tracing::debug!(reply, "phone service activation"),
        Err(e) => tracing::warn!(error = %e, "phone service activation failed"),
    }
    dbus.name_has_owner(name.into()).await.unwrap_or(false)
}
