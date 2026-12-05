//! The main window: the conversation list beside the open chat.
//!
//! On narrow screens the split view collapses into one page at a time, so the
//! same window works on a phone.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use adw::prelude::*;
use adw::{glib, gtk};
use futures_util::StreamExt;
use piopio_dbus::{AccountProxy, ConversationProxy, DaemonProxy, Dict, RosterProxy};
use zbus::zvariant::OwnedObjectPath;

use crate::chat::ChatPage;
use crate::client::{self, run};
use crate::dialogs;

/// One row in the conversation list: picture, name, when, the newest
/// message and the unread count, as Dino shows them.
struct Entry {
    account: String,
    proxy: ConversationProxy<'static>,
    row: gtk::ListBoxRow,
    name: gtk::Label,
    time: gtk::Label,
    preview: gtk::Label,
    pin: gtk::Image,
    mute: gtk::Image,
    badge: gtk::Label,
    avatar: adw::Avatar,
    last_activity: i64,
    pinned: bool,
    /// The newest message's preview, shown again when typing stops.
    preview_text: String,
    /// The newest message, so an edit or deletion of it shows here too.
    newest: Option<Dict>,
    unread: u32,
}

/// What the window shows about an account.
pub struct AccountInfo {
    pub path: OwnedObjectPath,
    pub jid: String,
    pub proxy: AccountProxy<'static>,
    pub roster: RosterProxy<'static>,
}

/// How long a connection problem lasts before the banner shows it.
const BANNER_DELAY: std::time::Duration = std::time::Duration::from_secs(4);

pub struct Window {
    pub window: adw::ApplicationWindow,
    split: adw::NavigationSplitView,
    list: gtk::ListBox,
    sidebar_stack: gtk::Stack,
    banner: adw::Banner,
    /// Bumped on every banner check, so a delayed reveal can tell it
    /// has been overtaken.
    banner_check: Cell<u64>,
    /// A delayed reveal is already counting down.
    banner_waiting: Cell<bool>,
    toasts: adw::ToastOverlay,
    entries: RefCell<HashMap<String, Entry>>,
    pub accounts: RefCell<Vec<Rc<AccountInfo>>>,
    open: RefCell<Option<(String, Rc<ChatPage>)>>,
    /// The Hide Images preference: pictures wait for a click.
    pub hide_images: Cell<bool>,
    /// What the daemon was last told the user is reading.
    viewing: RefCell<String>,
    /// Shown when no conversation is open.
    placeholder: adw::NavigationPage,
}

impl Window {
    pub fn new(app: &adw::Application) -> Rc<Self> {
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::Single)
            .css_classes(["navigation-sidebar", "conversation-list"])
            .build();
        list.set_sort_func(sort_rows);

        let empty = adw::StatusPage::builder()
            .icon_name(piopio_dbus::APP_ID)
            .title("Welcome to Piopio")
            .description("Add your XMPP account to start chatting.")
            .build();
        let add_button = gtk::Button::builder()
            .label("Add Account")
            .halign(gtk::Align::Center)
            .css_classes(["pill", "suggested-action"])
            .action_name("app.add-account")
            .build();
        empty.set_child(Some(&add_button));

        let no_chats = adw::StatusPage::builder()
            .icon_name("chat-message-new-symbolic")
            .title("No Chats Yet")
            .description("Start one with the + button.")
            .build();

        let sidebar_stack = gtk::Stack::new();
        let loading = crate::spinner();
        loading.set_halign(gtk::Align::Center);
        loading.set_valign(gtk::Align::Center);
        loading.set_size_request(32, 32);
        sidebar_stack.add_named(&loading, Some("loading"));
        sidebar_stack.add_named(&empty, Some("welcome"));
        sidebar_stack.add_named(&no_chats, Some("empty"));
        sidebar_stack.add_named(
            &gtk::ScrolledWindow::builder()
                .hscrollbar_policy(gtk::PolicyType::Never)
                .child(&list)
                .vexpand(true)
                .build(),
            Some("list"),
        );
        sidebar_stack.set_visible_child_name("loading");

        let menu = gtk::gio::Menu::new();
        let main = gtk::gio::Menu::new();
        main.append(Some("_Preferences"), Some("app.preferences"));
        main.append(Some("_Accounts"), Some("app.accounts"));
        main.append(Some("_About Piopio"), Some("app.about"));
        menu.append_section(None, &main);
        let quit = gtk::gio::Menu::new();
        quit.append(Some("_Quit"), Some("app.quit-fully"));
        menu.append_section(None, &quit);
        let new = gtk::gio::Menu::new();
        new.append(Some("_New Chat…"), Some("app.new-chat"));
        new.append(Some("_Join Group Chat…"), Some("app.join-room"));
        let header = adw::HeaderBar::new();
        header.pack_start(
            &gtk::MenuButton::builder()
                .icon_name("list-add-symbolic")
                .tooltip_text("New")
                .menu_model(&new)
                .build(),
        );
        header.pack_end(
            &gtk::MenuButton::builder()
                .icon_name("open-menu-symbolic")
                .tooltip_text("Main Menu")
                .menu_model(&menu)
                .primary(true)
                .build(),
        );
        let banner = adw::Banner::new("");
        banner.set_revealed(false);

        // Header bars stand out from the page throughout.
        let sidebar = adw::ToolbarView::builder()
            .top_bar_style(adw::ToolbarStyle::Raised)
            .build();
        sidebar.add_top_bar(&header);
        sidebar.add_top_bar(&banner);
        sidebar.set_content(Some(&sidebar_stack));

        let placeholder = adw::ToolbarView::builder()
            .top_bar_style(adw::ToolbarStyle::Raised)
            .build();
        placeholder.add_top_bar(&adw::HeaderBar::builder().show_title(false).build());
        placeholder.set_content(Some(
            &adw::StatusPage::builder()
                .icon_name("chat-message-new-symbolic")
                .title("No Chat Selected")
                .build(),
        ));

        let placeholder = adw::NavigationPage::new(&placeholder, "Chat");
        let split = adw::NavigationSplitView::builder()
            .sidebar(&adw::NavigationPage::new(&sidebar, "Piopio"))
            .content(&placeholder)
            .min_sidebar_width(280.0)
            .max_sidebar_width(420.0)
            .sidebar_width_fraction(0.32)
            .build();

        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&split));

        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title("Piopio")
            .default_width(900)
            .default_height(640)
            .width_request(360)
            .height_request(294)
            .content(&toasts)
            .build();
        let breakpoint = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
            adw::BreakpointConditionLengthType::MaxWidth,
            600.0,
            adw::LengthUnit::Sp,
        ));
        breakpoint.add_setter(&split, "collapsed", Some(&true.to_value()));
        window.add_breakpoint(breakpoint);

        let this = Rc::new(Self {
            window,
            split,
            list,
            sidebar_stack,
            banner,
            banner_check: Cell::new(0),
            banner_waiting: Cell::new(false),
            toasts,
            entries: RefCell::new(HashMap::new()),
            accounts: RefCell::new(Vec::new()),
            hide_images: Cell::new(false),
            open: RefCell::new(None),
            viewing: RefCell::default(),
            placeholder,
        });

        // Coming back to the window, or to the chat on a narrow one, reads
        // what arrived meanwhile.
        let weak = Rc::downgrade(&this);
        this.window.connect_is_active_notify(move |_| {
            if let Some(this) = weak.upgrade() {
                this.read_open_conversation();
            }
        });
        let weak = Rc::downgrade(&this);
        this.split.connect_show_content_notify(move |_| {
            if let Some(this) = weak.upgrade() {
                this.read_open_conversation();
            }
        });
        let weak = Rc::downgrade(&this);
        crate::timefmt::on_change(move || {
            if let Some(this) = weak.upgrade() {
                for entry in this.entries.borrow().values() {
                    entry
                        .time
                        .set_label(&crate::timefmt::short(entry.last_activity));
                }
            }
        });

        let weak = Rc::downgrade(&this);
        this.list.connect_row_activated(move |_, row| {
            if let Some(this) = weak.upgrade() {
                let path = row.widget_name().to_string();
                this.open_conversation(&path);
            }
        });

        let weak = Rc::downgrade(&this);
        glib::spawn_future_local(async move {
            if let Some(this) = weak.upgrade() {
                this.load().await;
            }
        });
        this
    }

    /// Whether the conversation `key` is in front of the user: open, its
    /// chat on screen (not hidden behind the list on a narrow window), and
    /// the window focused.
    fn reading(&self, key: &str) -> bool {
        let open = self.open.borrow().as_ref().is_some_and(|(k, _)| k == key);
        open && self.window.is_active()
            && (!self.split.is_collapsed() || self.split.shows_content())
    }

    /// Tells the daemon which conversation is in front of the user, so it
    /// notifies for every other one (and for this one once it isn't).
    fn report_viewing(&self) {
        let key = self
            .open
            .borrow()
            .as_ref()
            .map(|(k, _)| k.clone())
            .filter(|k| self.reading(k))
            .unwrap_or_default();
        if *self.viewing.borrow() == key {
            return;
        }
        self.viewing.replace(key.clone());
        glib::spawn_future_local(async move {
            let _ = run(async move {
                let bus = client::bus().await?;
                piopio_dbus::DaemonProxy::new(&bus)
                    .await?
                    .set_viewing(&key)
                    .await
            })
            .await;
        });
    }

    /// Marks the open conversation read if it has just come into view.
    fn read_open_conversation(&self) {
        self.report_viewing();
        let Some(key) = self.open.borrow().as_ref().map(|(k, _)| k.clone()) else {
            return;
        };
        if !self.reading(&key) {
            return;
        }
        let mut entries = self.entries.borrow_mut();
        let Some(entry) = entries.get_mut(&key) else {
            return;
        };
        if entry.unread == 0 {
            return;
        }
        set_unread(&entry.badge, &entry.row, 0);
        let proxy = entry.proxy.clone();
        glib::spawn_future_local(async move {
            let _ = run(async move { proxy.mark_read().await }).await;
        });
    }

    /// Follows a change of the Hide Images preference in the open chat.
    pub fn set_hide_images(&self, on: bool) {
        self.hide_images.set(on);
        if let Some((_, page)) = &*self.open.borrow() {
            page.redraw();
        }
    }

    pub fn toast(&self, text: &str) {
        self.toasts.add_toast(adw::Toast::new(text));
    }

    /// A toast that stays until it's dismissed, for something that matters.
    pub fn toast_until_dismissed(&self, text: &str) {
        self.toasts
            .add_toast(adw::Toast::builder().title(text).timeout(0).build());
    }

    /// Connects to the daemon (starting it if needed) and fills the window.
    async fn load(self: &Rc<Self>) {
        let bus = match client::bus().await {
            Ok(bus) => bus,
            Err(e) => return self.unreachable(&e),
        };
        // The daemon holds its name from the start but only answers once
        // its accounts are loaded (after the keyring opens, at login).
        let mut paths;
        let mut waited = 0;
        loop {
            paths = {
                let bus = bus.clone();
                run(async move { DaemonProxy::new(&bus).await?.list_accounts().await }).await
            };
            let starting = matches!(
                &paths,
                Err(zbus::Error::MethodError(name, _, _))
                    if name.as_str() == "org.freedesktop.DBus.Error.UnknownObject"
                        || name.as_str() == "org.freedesktop.DBus.Error.UnknownMethod"
            );
            if !starting || waited >= 600 {
                break;
            }
            waited += 1;
            glib::timeout_future(std::time::Duration::from_millis(500)).await;
        }
        let paths = match paths {
            Ok(paths) => paths,
            Err(e) => return self.unreachable(&e),
        };
        for path in paths {
            self.add_account_info(path).await;
        }
        {
            let bus = bus.clone();
            let hide = run(async move { DaemonProxy::new(&bus).await?.hide_images().await }).await;
            self.hide_images.set(hide.unwrap_or(false));
        }
        self.watch_objects(bus.clone());
        self.load_conversations(&bus).await;
        self.update_sidebar();
        // With Run in Background on, make sure the desktop allows it.
        let settings = run(async move {
            let d = DaemonProxy::new(&bus).await?;
            Ok::<_, zbus::Error>((d.run_in_background().await?, d.start_at_login().await?))
        })
        .await;
        if let Ok((background, login)) = settings
            && background
        {
            crate::background::ask(self, background, login);
        }
    }

    fn unreachable(&self, error: &zbus::Error) {
        let page = adw::StatusPage::builder()
            .icon_name("network-offline-symbolic")
            .title("Can't Reach the Piopio Service")
            .description(glib::markup_escape_text(&client::explain(error)).as_str())
            .build();
        self.sidebar_stack.add_named(&page, Some("unreachable"));
        self.sidebar_stack.set_visible_child_name("unreachable");
    }

    /// Learns about an account and follows its connection state.
    pub async fn add_account_info(self: &Rc<Self>, path: OwnedObjectPath) {
        if self.accounts.borrow().iter().any(|a| a.path == path) {
            return;
        }
        let Ok(bus) = client::bus().await else { return };
        let made = {
            let (bus, path) = (bus.clone(), path.clone());
            run(async move {
                let proxy = AccountProxy::builder(&bus)
                    .path(path.clone())?
                    .build()
                    .await?;
                let roster = RosterProxy::builder(&bus).path(path)?.build().await?;
                let jid = proxy.jid().await?;
                Ok::<_, zbus::Error>((proxy, roster, jid))
            })
            .await
        };
        let Ok((proxy, roster, jid)) = made else {
            return;
        };
        let info = Rc::new(AccountInfo {
            path,
            jid,
            proxy: proxy.clone(),
            roster: roster.clone(),
        });
        self.accounts.borrow_mut().push(info.clone());

        // Invitations to group chats → a toast with Join.
        let invitations = {
            let proxy = proxy.clone();
            client::forward(move || async move {
                let s = proxy.receive_room_invitation().await.ok()?;
                Some(s.filter_map(|i| async move {
                    let a = i.args().ok()?;
                    Some((
                        a.room().to_string(),
                        a.from().to_string(),
                        a.password().to_string(),
                    ))
                }))
            })
        };
        let weak = Rc::downgrade(self);
        let account = proxy.clone();
        glib::spawn_future_local(async move {
            while let Ok((room, from, password)) = invitations.recv().await {
                let Some(this) = weak.upgrade() else { break };
                let toast = adw::Toast::builder()
                    .title(
                        glib::markup_escape_text(&format!("{from} invited you to {room}")).as_str(),
                    )
                    .button_label("Join")
                    .timeout(0)
                    .build();
                let (account, w) = (account.clone(), Rc::downgrade(&this));
                toast.connect_button_clicked(move |_| {
                    let (account, room, password, w) =
                        (account.clone(), room.clone(), password.clone(), w.clone());
                    glib::spawn_future_local(async move {
                        let result = run(async move {
                            let mut options = HashMap::new();
                            if !password.is_empty() {
                                options.insert("password", zbus::zvariant::Value::from(password));
                            }
                            account.join_room(&room, "", options).await
                        })
                        .await;
                        let Some(w) = w.upgrade() else { return };
                        match result {
                            Ok(path) => {
                                w.add_conversation(path.clone()).await;
                                w.open_conversation(path.as_str());
                            }
                            Err(e) => w.toast(&client::explain(&e)),
                        }
                    });
                });
                this.toasts.add_toast(toast);
            }
        });

        // Connection state → banner.
        let changes = {
            let proxy = proxy.clone();
            client::forward(move || async move {
                let state = proxy.receive_state_changed().await;
                let error = proxy.receive_error_changed().await;
                Some(futures_util::stream::select(
                    state.map(|_| ()),
                    error.map(|_| ()),
                ))
            })
        };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            if let Some(this) = weak.upgrade() {
                this.update_banner().await;
            }
            while changes.recv().await.is_ok() {
                let Some(this) = weak.upgrade() else { break };
                this.update_banner().await;
            }
        });

        // Subscription requests → a question.
        let requests = {
            let roster = roster.clone();
            client::forward(move || async move { roster.receive_subscription_request().await.ok() })
        };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Ok(signal) = requests.recv().await {
                let Some(this) = weak.upgrade() else { break };
                if let Ok(args) = signal.args() {
                    dialogs::subscription_request(&this, &info, args.jid().to_string());
                }
            }
        });
        self.update_sidebar();
    }

    /// Connection problems show only once they've lasted a few seconds:
    /// logging in on start-up, or a quick reconnect, would otherwise
    /// flash a banner too briefly to read and bounce the list.
    async fn update_banner(self: &Rc<Self>) {
        let check = self.banner_check.get() + 1;
        self.banner_check.set(check);
        let problems = self.connection_problems().await;
        if self.banner_check.get() != check {
            return;
        }
        if problems.is_empty() {
            self.banner.set_revealed(false);
            return;
        }
        if self.banner.is_revealed() {
            self.show_problems(&problems);
            return;
        }
        if self.banner_waiting.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(BANNER_DELAY, move || {
            let Some(this) = weak.upgrade() else { return };
            this.banner_waiting.set(false);
            glib::spawn_future_local(async move {
                let check = this.banner_check.get() + 1;
                this.banner_check.set(check);
                let problems = this.connection_problems().await;
                if this.banner_check.get() == check && !problems.is_empty() {
                    this.show_problems(&problems);
                }
            });
        });
    }

    fn show_problems(&self, problems: &[String]) {
        self.banner
            .set_title(&glib::markup_escape_text(&problems.join("\n")));
        self.banner.set_revealed(true);
    }

    async fn connection_problems(&self) -> Vec<String> {
        let accounts: Vec<Rc<AccountInfo>> = self.accounts.borrow().clone();
        let mut problems = Vec::new();
        for account in accounts {
            let proxy = account.proxy.clone();
            let status = run(async move {
                let enabled = proxy.enabled().await.unwrap_or(false);
                let state = proxy.state().await.unwrap_or_default();
                let error = proxy.error().await.unwrap_or_default();
                (enabled, state, error)
            })
            .await;
            match status {
                (false, _, _) => {}
                (true, state, _) if state == "connected" => {}
                (true, state, error) if state == "error" => {
                    problems.push(format!("{}: {error}", account.jid));
                }
                (true, _, error) if !error.is_empty() => {
                    problems.push(format!("{}: {error}", account.jid));
                }
                (true, _, _) => problems.push(format!("Connecting {}…", account.jid)),
            }
        }
        problems
    }

    fn watch_objects(self: &Rc<Self>, bus: zbus::Connection) {
        let added = {
            let bus = bus.clone();
            client::forward(move || async move {
                let manager = zbus::fdo::ObjectManagerProxy::builder(&bus)
                    .destination(piopio_dbus::DAEMON_BUS_NAME)
                    .ok()?
                    .path(piopio_dbus::ROOT_PATH)
                    .ok()?
                    .build()
                    .await
                    .ok()?;
                let added = manager.receive_interfaces_added().await.ok()?;
                let removed = manager.receive_interfaces_removed().await.ok()?;
                Some(futures_util::stream::select(
                    added.filter_map(|s| async move {
                        let args = s.args().ok()?;
                        let interfaces: Vec<String> = args
                            .interfaces_and_properties()
                            .keys()
                            .map(|k| k.to_string())
                            .collect();
                        Some((true, args.object_path().to_owned().into(), interfaces))
                    }),
                    removed.filter_map(|s| async move {
                        let args = s.args().ok()?;
                        let interfaces: Vec<String> =
                            args.interfaces().iter().map(|k| k.to_string()).collect();
                        Some((false, args.object_path().to_owned().into(), interfaces))
                    }),
                ))
            })
        };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Ok((is_added, path, interfaces)) = added.recv().await {
                let Some(this) = weak.upgrade() else { break };
                let path: OwnedObjectPath = path;
                let has = |name: &str| interfaces.iter().any(|i| i == name);
                if is_added && crate::calls::is_call(&interfaces) {
                    // Only ringing incoming calls open by themselves;
                    // our own outgoing ones are opened where they start.
                    let bus = client::bus().await.ok();
                    let p = path.clone();
                    let ringing = match bus {
                        Some(bus) => run(async move {
                            let proxy = piopio_dbus::CallProxy::builder(&bus)
                                .path(p)?
                                .build()
                                .await?;
                            Ok::<_, zbus::Error>(
                                proxy.direction().await? == "incoming"
                                    && proxy.state().await? == "ringing",
                            )
                        })
                        .await
                        .unwrap_or(false),
                        None => false,
                    };
                    if ringing {
                        this.window.present();
                        crate::calls::open(&this, path).await;
                    }
                } else if is_added && has("net.dunevent.Piopio.Conversation") {
                    this.add_conversation(path).await;
                } else if is_added && has("net.dunevent.Piopio.Account") {
                    this.add_account_info(path).await;
                } else if !is_added && has("net.dunevent.Piopio.Conversation") {
                    this.remove_conversation(path.as_str());
                } else if !is_added && has("net.dunevent.Piopio.Account") {
                    this.accounts.borrow_mut().retain(|a| a.path != path);
                    this.update_sidebar();
                    this.update_banner().await;
                }
            }
        });
    }

    async fn load_conversations(self: &Rc<Self>, bus: &zbus::Connection) {
        let bus = bus.clone();
        let paths = run(async move {
            let manager = zbus::fdo::ObjectManagerProxy::builder(&bus)
                .destination(piopio_dbus::DAEMON_BUS_NAME)?
                .path(piopio_dbus::ROOT_PATH)?
                .build()
                .await?;
            let objects = manager.get_managed_objects().await?;
            Ok::<_, zbus::Error>(
                objects
                    .into_iter()
                    .filter(|(_, ifaces)| {
                        ifaces
                            .keys()
                            .any(|k| k.as_str() == "net.dunevent.Piopio.Conversation")
                    })
                    .map(|(p, _)| p)
                    .collect::<Vec<_>>(),
            )
        })
        .await
        .unwrap_or_default();
        for path in paths {
            self.add_conversation(path).await;
        }
    }

    /// Adds a row for a conversation and keeps it current.
    pub async fn add_conversation(self: &Rc<Self>, path: OwnedObjectPath) {
        let key = path.as_str().to_owned();
        if self.entries.borrow().contains_key(&key) {
            return;
        }
        let Ok(bus) = client::bus().await else { return };
        let loaded = {
            let path = path.clone();
            run(async move {
                let proxy = ConversationProxy::builder(&bus).path(path)?.build().await?;
                let title = proxy.title().await?;
                let unread = proxy.unread().await?;
                let last = proxy.last_activity().await?;
                let pinned = proxy.pinned().await?;
                let muted = proxy.muted().await.unwrap_or_default();
                let kind = proxy.kind().await.unwrap_or_default();
                let newest = proxy.get_messages("", 1).await?.into_iter().next();
                let picture = proxy.avatar().await.unwrap_or_default();
                Ok::<_, zbus::Error>((
                    proxy, title, unread, last, pinned, muted, kind, newest, picture,
                ))
            })
            .await
        };
        let Ok((proxy, title, unread, last, pinned, muted, kind, newest, picture)) = loaded else {
            return;
        };
        if self.entries.borrow().contains_key(&key) {
            return;
        }
        let room = kind == "room";

        let avatar = adw::Avatar::new(40, Some(&title), true);
        set_avatar_image(&avatar, &picture);
        let name = gtk::Label::builder()
            .label(&title)
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .css_classes(["name"])
            .build();
        let flag = |icon: &str, tip: &str| {
            gtk::Image::builder()
                .icon_name(icon)
                .tooltip_text(tip)
                .pixel_size(12)
                .css_classes(["flag"])
                .build()
        };
        let mute = flag("notifications-disabled-symbolic", "Muted");
        mute.set_visible(muted == "always");
        let pin = flag("view-pin-symbolic", "Pinned");
        pin.set_visible(pinned);
        let time = gtk::Label::builder()
            .label(crate::timefmt::short(last))
            .css_classes(["time", "dim-label"])
            .build();
        let top = gtk::Box::builder().spacing(6).build();
        top.append(&name);
        top.append(&mute);
        top.append(&pin);
        top.append(&time);

        let preview_text = newest
            .as_ref()
            .map(|m| preview(m, room))
            .unwrap_or_default();
        let preview_label = gtk::Label::builder()
            .label(&preview_text)
            .use_markup(true)
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .single_line_mode(true)
            .css_classes(["preview"])
            .build();
        let badge = gtk::Label::builder()
            .css_classes(["unread-badge"])
            .valign(gtk::Align::Center)
            .build();
        let bottom = gtk::Box::builder().spacing(6).build();
        bottom.append(&preview_label);
        bottom.append(&badge);

        let text = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(2)
            .valign(gtk::Align::Center)
            .hexpand(true)
            .build();
        text.append(&top);
        text.append(&bottom);
        let content = gtk::Box::builder()
            .spacing(10)
            .css_classes(["conversation-row"])
            .build();
        content.append(&avatar);
        content.append(&text);
        let row = gtk::ListBoxRow::builder()
            .child(&content)
            .activatable(true)
            .name(key.as_str())
            .build();
        set_unread(&badge, &row, unread);
        let account = key.split("/conversation/").next().unwrap_or("").to_owned();
        self.list.append(&row);
        self.entries.borrow_mut().insert(
            key.clone(),
            Entry {
                account,
                proxy: proxy.clone(),
                row: row.clone(),
                name,
                time,
                preview: preview_label,
                pin,
                mute,
                badge,
                avatar,
                last_activity: last,
                pinned,
                preview_text,
                newest,
                unread,
            },
        );
        store_sort_keys(&row, last, pinned);
        store_sort_name(&row, &title);
        self.list.invalidate_sort();
        self.update_sidebar();

        // Follow new messages, unread count, title, picture and flags.
        let events = {
            let proxy = proxy.clone();
            client::forward(move || async move {
                let added = proxy.receive_message_added().await.ok()?;
                let changed = proxy.receive_message_changed().await.ok()?;
                let unread = proxy.receive_unread_changed().await;
                let title = proxy.receive_title_changed().await;
                let last = proxy.receive_last_activity_changed().await;
                let picture = proxy.receive_avatar_changed().await;
                let pinned = proxy.receive_pinned_changed().await;
                let muted = proxy.receive_muted_changed().await;
                let typing = proxy.receive_peer_state_changed().await;
                Some(futures_util::stream::select_all([
                    pinned
                        .filter_map(|c| async move { c.get().await.ok().map(RowEvent::Pinned) })
                        .boxed(),
                    muted
                        .filter_map(|c| async move { c.get().await.ok().map(RowEvent::Muted) })
                        .boxed(),
                    typing
                        .filter_map(|c| async move { c.get().await.ok().map(RowEvent::Typing) })
                        .boxed(),
                    picture
                        .filter_map(|c| async move { c.get().await.ok().map(RowEvent::Avatar) })
                        .boxed(),
                    added
                        .filter_map(|s| async move {
                            s.args()
                                .ok()
                                .map(|a| RowEvent::Message(a.message().clone()))
                        })
                        .boxed(),
                    changed
                        .filter_map(|s| async move {
                            s.args()
                                .ok()
                                .map(|a| RowEvent::Changed(a.id().to_string(), a.changes().clone()))
                        })
                        .boxed(),
                    unread
                        .filter_map(|c| async move { c.get().await.ok().map(RowEvent::Unread) })
                        .boxed(),
                    title
                        .filter_map(|c| async move { c.get().await.ok().map(RowEvent::Title) })
                        .boxed(),
                    last.filter_map(|c| async move { c.get().await.ok().map(RowEvent::Activity) })
                        .boxed(),
                ]))
            })
        };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Ok(event) = events.recv().await {
                let Some(this) = weak.upgrade() else { break };
                this.row_event(&key, event, room);
            }
        });
    }

    fn row_event(&self, key: &str, event: RowEvent, room: bool) {
        let mut entries = self.entries.borrow_mut();
        let Some(entry) = entries.get_mut(key) else {
            return;
        };
        match event {
            RowEvent::Message(m) => {
                entry.preview_text = preview(&m, room);
                entry.preview.set_markup(&entry.preview_text);
                entry.preview.remove_css_class("typing");
                entry.newest = Some(m);
            }
            // Only the newest message shows here.
            RowEvent::Changed(id, changes) => {
                let Some(newest) = entry.newest.as_mut() else {
                    return;
                };
                if text(newest, "id") != id {
                    return;
                }
                newest.extend(changes);
                entry.preview_text = preview(newest, room);
                if !entry.preview.has_css_class("typing") {
                    entry.preview.set_markup(&entry.preview_text);
                }
            }
            RowEvent::Typing(state) => {
                if state == "composing" {
                    entry.preview.set_markup("typing…");
                    entry.preview.add_css_class("typing");
                } else {
                    entry.preview.set_markup(&entry.preview_text);
                    entry.preview.remove_css_class("typing");
                }
            }
            RowEvent::Unread(n) => {
                entry.unread = n;
                if n > 0 && self.reading(key) {
                    // On screen right now: read, so never shown as new.
                    let proxy = entry.proxy.clone();
                    glib::spawn_future_local(async move {
                        let _ = run(async move { proxy.mark_read().await }).await;
                    });
                    set_unread(&entry.badge, &entry.row, 0);
                } else {
                    set_unread(&entry.badge, &entry.row, n);
                }
            }
            RowEvent::Title(t) => {
                entry.name.set_label(&t);
                entry.avatar.set_text(Some(&t));
                store_sort_name(&entry.row, &t);
            }
            RowEvent::Avatar(path) => set_avatar_image(&entry.avatar, &path),
            RowEvent::Muted(m) => entry.mute.set_visible(m == "always"),
            RowEvent::Pinned(p) => {
                entry.pinned = p;
                entry.pin.set_visible(p);
                store_sort_keys(&entry.row, entry.last_activity, p);
                drop(entries);
                self.list.invalidate_sort();
            }
            RowEvent::Activity(t) => {
                entry.last_activity = t;
                entry.time.set_label(&crate::timefmt::short(t));
                store_sort_keys(&entry.row, t, entry.pinned);
                drop(entries);
                self.list.invalidate_sort();
            }
        }
    }

    fn remove_conversation(&self, key: &str) {
        if let Some(entry) = self.entries.borrow_mut().remove(key) {
            self.list.remove(&entry.row);
        }
        let was_open = self.open.borrow().as_ref().is_some_and(|(k, _)| k == key);
        if was_open {
            self.open.borrow_mut().take();
            self.report_viewing();
            self.split.set_content(Some(&self.placeholder));
            self.split.set_show_content(false);
        }
        self.update_sidebar();
    }

    fn update_sidebar(&self) {
        let name = if self.accounts.borrow().is_empty() {
            "welcome"
        } else if self.entries.borrow().is_empty() {
            "empty"
        } else {
            "list"
        };
        if self.sidebar_stack.visible_child_name().as_deref() != Some("unreachable") {
            self.sidebar_stack.set_visible_child_name(name);
        }
    }

    /// Shows a conversation (from the list, a notification or a new chat).
    pub fn open_conversation(self: &Rc<Self>, path: &str) {
        let Some((proxy, account)) = self
            .entries
            .borrow()
            .get(path)
            .map(|e| (e.proxy.clone(), e.account.clone()))
        else {
            // It may not be listed yet (just created); try again shortly.
            let (weak, path) = (Rc::downgrade(self), path.to_owned());
            glib::spawn_future_local(async move {
                let Some(this) = weak.upgrade() else { return };
                if let Ok(p) = OwnedObjectPath::try_from(path.clone()) {
                    this.add_conversation(p).await;
                }
                if this.entries.borrow().contains_key(&path) {
                    this.open_conversation(&path);
                }
            });
            return;
        };
        let jid = self
            .accounts
            .borrow()
            .iter()
            .find(|a| a.path.as_str() == account)
            .map(|a| a.jid.clone())
            .unwrap_or_default();
        let page = ChatPage::new(self, proxy, jid);
        self.split.set_content(Some(&page.page));
        self.split.set_show_content(true);
        if let Some(entry) = self.entries.borrow().get(path) {
            self.list.select_row(Some(&entry.row));
        }
        *self.open.borrow_mut() = Some((path.to_owned(), page));
        self.report_viewing();
    }
}

enum RowEvent {
    Message(Dict),
    /// A message's id and what changed in it.
    Changed(String, Dict),
    Unread(u32),
    Title(String),
    Activity(i64),
    Avatar(String),
    Pinned(bool),
    Muted(String),
    Typing(String),
}

/// Shows a picture file in an avatar (or the initials when there's none).
pub fn set_avatar_image(avatar: &adw::Avatar, path: &str) {
    let texture = (!path.is_empty())
        .then(|| gtk::gdk::Texture::from_filename(path).ok())
        .flatten();
    avatar.set_custom_image(texture.as_ref());
}

fn text(dict: &Dict, key: &str) -> String {
    dict.get(key)
        .and_then(|v| String::try_from(v.try_clone().ok()?).ok())
        .unwrap_or_default()
}

/// The conversation list's line about the newest message, as Pango markup:
/// the first line of text, or what kind of file was shared, in italics.
fn preview(m: &Dict, room: bool) -> String {
    let esc = |s: &str| glib::markup_escape_text(s).to_string();
    let flag = |k: &str| {
        m.get(k)
            .and_then(|v| bool::try_from(v).ok())
            .unwrap_or(false)
    };
    let body = text(m, "body");
    let first_line = body.lines().next().unwrap_or("").to_owned();
    let is_link = first_line.starts_with("aesgcm://")
        || first_line.starts_with("https://")
        || first_line.starts_with("http://");
    // A file: one being sent (no link yet, only its state), an encrypted
    // file link, a link the daemon knows as a file, or a message that is
    // only a link to a picture, video or sound.
    let ext_of = |s: &str| {
        let path = s.split(['?', '#']).next().unwrap_or("");
        let last = path.rsplit('/').next().unwrap_or("");
        last.rsplit_once('.')
            .map(|(_, e)| e.to_lowercase())
            .unwrap_or_default()
    };
    let media_ext = |e: &str| {
        matches!(
            e,
            "jpg"
                | "jpeg"
                | "png"
                | "gif"
                | "webp"
                | "apng"
                | "heic"
                | "avif"
                | "mp4"
                | "webm"
                | "mkv"
                | "mov"
                | "ogg"
                | "opus"
                | "mp3"
                | "m4a"
                | "aac"
                | "wav"
        )
    };
    let only_a_link =
        is_link && !first_line.contains(char::is_whitespace) && body.lines().count() == 1;
    let is_file = !text(m, "file-state").is_empty()
        || first_line.starts_with("aesgcm://")
        || (is_link && !text(m, "file-name").is_empty())
        || (only_a_link && media_ext(&ext_of(&first_line)));
    let line = if flag("retracted") {
        "<i>Message deleted</i>".to_owned()
    } else if text(m, "encryption") == "omemo-failed" {
        "<i>Encrypted message</i>".to_owned()
    } else if is_file {
        let mime = text(m, "file-mime");
        let name = text(m, "file-name");
        let ext = if name.is_empty() {
            ext_of(&first_line)
        } else {
            ext_of(&name)
        };
        let ext = ext.as_str();
        let kind = if mime.starts_with("image/")
            || matches!(
                ext,
                "jpg" | "jpeg" | "png" | "gif" | "webp" | "apng" | "heic"
            ) {
            "Image"
        } else if mime.starts_with("video/") || matches!(ext, "mp4" | "webm" | "mkv" | "mov") {
            "Video"
        } else if mime.starts_with("audio/")
            || matches!(ext, "ogg" | "opus" | "mp3" | "m4a" | "aac" | "wav")
        {
            "Audio"
        } else {
            "File"
        };
        format!("<i>{kind}</i>")
    } else {
        esc(&first_line)
    };
    if flag("outgoing") {
        format!("Me: {line}")
    } else if room {
        let sender = text(m, "sender");
        let nick = sender.rsplit_once('/').map(|(_, n)| n).unwrap_or("");
        if nick.is_empty() {
            line
        } else {
            format!("{}: {line}", esc(nick))
        }
    } else {
        line
    }
}

fn set_unread(badge: &gtk::Label, row: &gtk::ListBoxRow, unread: u32) {
    badge.set_visible(unread > 0);
    badge.set_label(&unread.to_string());
    if unread > 0 {
        row.add_css_class("unread");
    } else {
        row.remove_css_class("unread");
    }
}

// Rows sort pinned first, then by last activity, newest first. The keys
// live on the row itself so the sort function needs no window access.
fn store_sort_keys(row: &gtk::ListBoxRow, last_activity: i64, pinned: bool) {
    unsafe {
        row.set_data("piopio-last", last_activity);
        row.set_data("piopio-pinned", pinned);
    }
}

fn sort_keys(row: &gtk::ListBoxRow) -> (bool, i64) {
    unsafe {
        let last = row
            .data::<i64>("piopio-last")
            .map(|p| *p.as_ref())
            .unwrap_or(0);
        let pinned = row
            .data::<bool>("piopio-pinned")
            .map(|p| *p.as_ref())
            .unwrap_or(false);
        (pinned, last)
    }
}

/// Pinned first, then the most recently active, then by name (as Dino).
fn sort_rows(a: &gtk::ListBoxRow, b: &gtk::ListBoxRow) -> gtk::Ordering {
    let (pa, la) = sort_keys(a);
    let (pb, lb) = sort_keys(b);
    (pb, lb)
        .cmp(&(pa, la))
        .then_with(|| sort_name(a).cmp(&sort_name(b)))
        .into()
}

fn store_sort_name(row: &gtk::ListBoxRow, name: &str) {
    unsafe {
        row.set_data("piopio-name", name.to_lowercase());
    }
}

fn sort_name(row: &gtk::ListBoxRow) -> String {
    unsafe {
        row.data::<String>("piopio-name")
            .map(|p| p.as_ref().clone())
            .unwrap_or_default()
    }
}
