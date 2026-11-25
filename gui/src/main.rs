use anyhow::{anyhow, bail};
use eframe::Frame;
use egui::menu::{MenuButton, MenuConfig};
use egui::{
    DragValue, Modal, PopupCloseBehavior, RichText, ScrollArea, Sense, TextEdit, TextStyle, Ui,
    WidgetText,
};
use egui_extras::Column;
use hxy_core::{ByteLen, ByteRange, HexSource};
use hxy_view::{EditMode, HexEditorExt};
use nvmetool::nvme::compute::MemRange;
use nvmetool::nvme::subsys_mem::{MemNsHandle, MemOwnedIo};
use nvmetool::nvme::{CommandSetHandle, Key, KeyValueNs, NsHandle, NvmeController};
use std::collections::{BTreeSet, HashMap};
use std::error::Error;
use std::fmt::{Debug, Display, Formatter, Write as _};
use std::fs;
use std::io::{ErrorKind, Write as _};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{error, info, instrument, warn};

fn main() {
    setup_logging().unwrap();
    info!("Starting");
    eframe::run_native(
        "nvmetool",
        eframe::NativeOptions::default(),
        Box::new(|cc| Ok(Box::new(WindowState::new(cc)))),
    )
    .unwrap();
}

struct WindowState {
    file_path: String,
    ctl: Option<NvmeController>,
    sts: String,
    kv_cache: HashMap<u32, KvCache>,

    selected_namespace: Option<u32>,
    ns_window: NamespaceWindow,
}

impl WindowState {
    fn new(_ctx: &eframe::CreationContext<'_>) -> Self {
        Self {
            file_path: String::new(),
            ctl: None,
            sts: String::new(),
            kv_cache: HashMap::new(),
            selected_namespace: None,
            ns_window: NamespaceWindow::None,
        }
    }

    #[instrument(skip_all)]
    fn draw_main_dialog(&mut self, ui: &mut Ui) {
        match self.ctl {
            None => self.show_ctl(ui),
            Some(_) => {
                let p_height = ui.available_height();

                ui.horizontal(|ui| {
                    ui.set_height(p_height);

                    ui.vertical(|ui| {
                        self.draw_ns_table(ui);
                    });

                    ui.vertical(|ui| {
                        self.draw_inferior(ui);
                    });
                });
            }
        }
    }

    fn show_ctl(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.label("Controller path");
            ui.add(TextEdit::singleline(&mut self.file_path).hint_text("/dev/nvme0"));
            if ui.add(egui::widgets::Button::new("Open")).clicked() {
                if let Err(e) = self.open_ctl() {
                    self.sts = e.root_cause().to_string();
                }
            };
        });
    }

    #[instrument(skip(self), fields(name = %self.file_path))]
    fn open_ctl(&mut self) -> anyhow::Result<()> {
        let ctl = match NvmeController::new(&self.file_path) {
            Ok(ctl) => ctl,
            Err(e) => {
                error!("Failed to acquire controller {e}");
                return Err(e);
            }
        };
        info!("Opened file");
        self.ctl = Some(ctl);
        let Some(ctl) = &mut self.ctl else {
            unreachable!()
        };
        // On error the NS list is not populated.
        let _ = ctl
            .ns_fetch()
            .inspect_err(|e| error!("Got error {e:?} when fetching namespace list"));
        Ok(())
    }

    fn draw_ns_table(&mut self, ui: &mut Ui) {
        let Some(ref ctl) = self.ctl else {
            panic!("Attempted to draw NS table but controller not loaded")
        };
        let table = egui_extras::TableBuilder::new(ui)
            .striped(true)
            .column(Column::auto())
            .sense(Sense::CLICK)
            .vscroll(true);
        let table = table.header(20.0, |mut header| {
            header.col(|ui| {
                ui.strong("Namespace");
            });
        });

        table.body(|mut body| {
            for (ns, csi) in ctl.namespaces() {
                body.row(16.0, |mut row| {
                    if self.selected_namespace.is_some_and(|n| n == *ns) {
                        row.set_selected(true)
                    }

                    row.col(|ui| {
                        match csi {
                            1 | 3 | 4 => ui.label(format!("{ns}")),
                            _ => ui.label(WidgetText::RichText(Arc::new(
                                RichText::new(format!("{ns}")).strikethrough(),
                            ))),
                        };
                    });

                    if row.response().clicked() {
                        self.selected_namespace = Some(*ns);
                    };
                })
            }
        });
    }

    fn draw_inferior(&mut self, ui: &mut Ui) {
        // If the selected NS and the current NS is different, then the user has selected a new NS,
        // and so we need to update the window state.
        if !self
            .selected_namespace
            .is_some_and(|ns| self.ns_window.is_ns(ns))
        {
            self.update_ns_window()
        }

        match self.ns_window {
            NamespaceWindow::None => {}
            NamespaceWindow::Kv(ref mut window_state) => {
                let Some(cache) = self.kv_cache.get_mut(&window_state.nsid) else {
                    unreachable!()
                };
                let Some(ref ctl) = self.ctl else {
                    unreachable!()
                };
                let Some(Ok(CommandSetHandle::KeyValue(ref kvns))) = ctl
                    .ns_handle(window_state.nsid)
                    .map(|ns_handle| ns_handle.into_cmd_set_handle())
                else {
                    unreachable!()
                };

                window_state.draw(cache, kvns, ui);
            }
            NamespaceWindow::Slm(ref mut window_state) => {
                let Some(ref ctl) = self.ctl else {
                    unreachable!()
                };
                let Some(Ok(CommandSetHandle::SubsysLocalMemory(_))) = ctl
                    .ns_handle(window_state.nsid)
                    .map(|ns_handle| ns_handle.into_cmd_set_handle())
                else {
                    unreachable!()
                };
                window_state.draw(ui)
            }
            NamespaceWindow::Compute(ref mut window_state) => window_state.draw(ui),
        }
    }

    /// Upon changing the target NS, this fn must be called to update the namespace window.
    #[instrument(skip_all)]
    fn update_ns_window(&mut self) {
        info!(selected = self.selected_namespace, "Updating NS window");
        let Some(ns) = self.selected_namespace else {
            self.ns_window = NamespaceWindow::None;
            return;
        };

        let Some(ref ctl) = self.ctl else {
            unreachable!()
        };
        let Some(cmd_set) = ctl.namespaces().get(&ns) else {
            panic!("Invalid namespace");
        };

        match cmd_set {
            1 => {
                self.ns_window = NamespaceWindow::Kv(KvKeyListWindow::new(ns));

                let Some(nv_handle) = ctl.ns_handle(ns) else {
                    warn!("Failed to get NS handle");
                    self.ns_window = NamespaceWindow::None;
                    return;
                };
                let Ok(CommandSetHandle::KeyValue(kvns)) = nv_handle.into_cmd_set_handle() else {
                    error!("Failed to get ns command set handle");
                    self.ns_window = NamespaceWindow::None;
                    return;
                };

                match KvCache::new(&kvns) {
                    Ok(cached) => {
                        self.kv_cache.entry(ns).or_insert(cached);
                    }
                    Err(e) => {
                        error!("Failed to get NS info for {ns} - err {e}");
                        self.ns_window = NamespaceWindow::None;
                        return;
                    }
                };

                self.ns_window = NamespaceWindow::Kv(KvKeyListWindow::new(ns));
            }
            3 => {
                let Some(ns_handle) = ctl.ns_handle(ns) else {
                    return;
                };

                let Ok(CommandSetHandle::SubsysLocalMemory(handle)) =
                    ns_handle.into_cmd_set_handle()
                else {
                    unreachable!()
                };

                match SlmWindow::new(&handle, ns) {
                    Ok(w) => self.ns_window = NamespaceWindow::Slm(w),
                    Err(e) => {
                        error!("Failed to get Slm window {e}");
                        return;
                    }
                };
                info!("Updated namespace window");
            }
            4 => {
                let Some(ns_handle) = ctl.ns_handle(ns) else {
                    return;
                };
                match ComputeNsWindow::new(ns_handle) {
                    Ok(w) => self.ns_window = NamespaceWindow::Compute(w),
                    Err(e) => {
                        error!("Failed to construct compute window {e}");
                    }
                }
            }

            _ => {}
        };
    }
}

enum NamespaceWindow {
    None,
    Kv(KvKeyListWindow),
    Slm(SlmWindow),
    Compute(ComputeNsWindow),
}

impl NamespaceWindow {
    fn is_ns(&self, ns: u32) -> bool {
        match self {
            NamespaceWindow::Kv(KvKeyListWindow { nsid, .. }) => *nsid == ns,
            NamespaceWindow::Slm(SlmWindow { nsid, .. }) => *nsid == ns,
            NamespaceWindow::Compute(ComputeNsWindow { nsid, .. }) => *nsid == ns,
            NamespaceWindow::None => false,
        }
    }
}

impl eframe::App for WindowState {
    #[instrument(skip_all)]
    fn ui(&mut self, ui: &mut Ui, _frame: &mut Frame) {
        egui::CentralPanel::default().show(ui, |ui| {
            ui.vertical(|ui| {
                self.draw_main_dialog(ui);
                ui.label(&self.sts);
            })
        });
    }
}

struct KvCache {
    updated: Instant,
    update_freq: Duration,
    keys: BTreeSet<Key>,
}

struct KvKeyListWindow {
    nsid: u32,
    selected: Option<Key>,
    add_menu: Option<AddKey>,
    key_modal: Option<KeyModal>,
}

impl KvKeyListWindow {
    fn new(nsid: u32) -> Self {
        Self {
            nsid,
            selected: None,
            add_menu: None,
            key_modal: None,
        }
    }

    fn draw(&mut self, cache: &mut KvCache, ns: &KeyValueNs, ui: &mut Ui) {
        let menuconfig = {
            let mut mcfg = MenuConfig::new();
            mcfg.close_behavior = PopupCloseBehavior::CloseOnClickOutside;
            mcfg
        };
        let mut menu = MenuButton::new("Add entry");
        menu.config = Some(menuconfig);

        menu.ui(ui, |ui| {
            if let Some((key, data)) = self.add_menu.get_or_insert(AddKey::new()).draw(ui) {
                match ns.store(key, data.into_boxed_slice()) {
                    Ok(()) => {
                        cache.update_keys(&ns).unwrap();
                        ui.close();
                    }
                    Err(e) => error!("Failed to store key: {e}"),
                }
            }
        });

        if let Some(modal) = &mut self.key_modal {
            Modal::new(egui::Id::unique("Key modal")).show(ui.ctx(), |ui| modal.draw(ui));

            match modal.action.take() {
                Some(KeyModalAction::Exist) => match ns.exist(modal.key) {
                    Ok(state) => modal.exist = Some(state),
                    Err(e) => {
                        error!("Got {e} while for 'exist' assuming not present");
                        modal.exist = Some(false)
                    }
                },
                Some(KeyModalAction::Delete) => match ns.delete(modal.key) {
                    Ok(_) => {
                        self.key_modal = None;
                    }
                    Err(e) => error!("Failed to delete {e}"),
                },
                Some(KeyModalAction::Close) => {
                    self.key_modal = None;
                }
                None => {}
            }
        }

        let Ok(_) = cache.try_update_keys(ns) else {
            error!("Failed to update keys");
            return;
        };
        let table = egui_extras::TableBuilder::new(ui)
            .id_salt(5555)
            .striped(true)
            .vscroll(true)
            .sense(Sense::CLICK)
            .column(Column::auto())
            .header(20.0, |mut header| {
                header.col(|ui| {
                    ui.strong("keys");
                    ui.set_width(100.0)
                });
            });

        table.body(|mut body| {
            for key in cache.keys.iter().rev() {
                body.row(16.0, |mut row| {
                    row.col(|ui| {
                        ui.label(format!("{key}"));
                    });

                    if self.selected.is_some_and(|n| n == *key) {
                        info!("Key {key} selected");
                        row.set_selected(true)
                    }

                    if row.response().clicked() {
                        info!("Set selected key {key}");
                        self.selected = Some(*key);
                    }
                    if row.response().double_clicked() {
                        match KeyModal::new(ns, *key) {
                            Ok(modal) => self.key_modal = Some(modal),
                            Err(e) => error!("Failed to get key value {e}"),
                        }
                    }
                })
            }
        });
    }
}

impl KvCache {
    const UPDATE_LATENCY: Duration = Duration::from_secs(30);

    fn new(ns: &KeyValueNs) -> anyhow::Result<Self> {
        let mut this = Self {
            updated: Instant::now(),
            update_freq: Self::UPDATE_LATENCY,
            keys: BTreeSet::new(),
        };

        this.update_keys(ns)?;
        Ok(this)
    }

    /// Checks the keys age, if they're too old updates th keys.
    fn try_update_keys(&mut self, ns: &KeyValueNs) -> anyhow::Result<()> {
        if self.updated.elapsed() > self.update_freq {
            self.update_keys(ns)?;
            self.updated = Instant::now();
        }
        Ok(())
    }

    fn update_keys(&mut self, ns: &KeyValueNs) -> anyhow::Result<()> {
        let mut input_buffer = vec![0u8; 0x1000].into_boxed_slice();
        let Ok(mut last_key) = Key::from_slice(&[]) else {
            unreachable!()
        };

        self.keys.clear();
        loop {
            let keys = ns.list(last_key, input_buffer)?;
            for k in keys.iter() {
                last_key = k;

                self.keys.insert(k);
            }
            if keys.is_last() {
                break Ok(());
            }

            input_buffer = keys.to_raw();
        }
    }
}

struct AddKey {
    key_len: String,
    key_value: String,
    input_file: String,
    status: String,
}

impl AddKey {
    fn new() -> Self {
        AddKey {
            key_len: String::new(),
            key_value: String::new(),
            input_file: String::new(),
            status: String::new(),
        }
    }

    fn draw(&mut self, ui: &mut Ui) -> Option<(Key, Vec<u8>)> {
        ui.vertical(|ui| {
            let rc = ui
                .horizontal(|ui| {
                    ui.add(
                        TextEdit::singleline(&mut self.key_len)
                            .hint_text("len")
                            .char_limit(2)
                            .desired_width(30.0),
                    );

                    ui.add(
                        TextEdit::singleline(&mut self.key_value)
                            .hint_text("key")
                            .desired_width(100.0),
                    );
                    ui.add(
                        TextEdit::singleline(&mut self.input_file)
                            .hint_text("file")
                            .desired_width(100.0),
                    );

                    if ui.button("Save").clicked() {
                        match self.get_status() {
                            Ok(status) => return Some(status),
                            Err(sts) => self.status = sts,
                        };
                    };
                    None
                })
                .inner;
            ui.label(&self.status);

            rc
        })
        .inner
    }

    fn get_status(&self) -> Result<(Key, Vec<u8>), String> {
        let len: usize = self
            .key_len
            .parse()
            .map_err(|_| String::from("Key len is not a number"))?;
        if len > 16 {
            return Err(String::from("Key len cannot be greater than 16"));
        }
        let value: u128 = self
            .key_value
            .parse()
            .map_err(|_| String::from("Key value is not a number"))?;
        let mask = (1u128 << (len * 8)) - 1;
        if !mask & value != 0 {
            return Err(String::from("Key value is larger than key len"));
        }
        // Unreachable because the key len is sanitized.
        let Ok(k) = Key::from_slice(&value.to_le_bytes()[..len]) else {
            unreachable!()
        };

        if self.input_file.is_empty() {
            Ok((k, Vec::new()))
        } else {
            let data = fs::read(&self.input_file).map_err(|e| format!("{}", e))?;
            Ok((k, data))
        }
    }
}

struct KeyModal {
    key: Key,
    key_data_raw: Box<[u8]>,
    display_string: String,
    action: Option<KeyModalAction>,
    exist: Option<bool>,
}

enum KeyModalAction {
    Close,
    Delete,
    Exist,
}

impl KeyModal {
    #[instrument(skip_all, fields(key = %key))]
    fn new(ns: &KeyValueNs, key: Key) -> anyhow::Result<Self> {
        let data;
        info!("Attempting to determine value len");
        match ns.retrieve(key, &[]) {
            Ok(0) => {
                info!("Value len is 0 bytes");
                data = vec![]
            }
            Ok(len) => {
                info!("Value len is {len} bytes");
                let b = vec![0; len as usize];
                ns
                    .retrieve(key, &b) // `len` is guaranteed to not be greater than u32::MAX
                    .map_err(|e| anyhow::format_err!("Failed to retrieve {key}: {e}"))?;
                data = b;
            }
            Err(e) => {
                error!("Failed");
                bail!("Failed to retrieve key {key}: {e}");
            }
        }

        info!("Fetching hexdump for data");
        let hexdump = std::process::Command::new("hexdump")
            .args(["-CL"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;

        hexdump.stdin.as_ref().unwrap().write_all(&data)?;
        let output = hexdump.wait_with_output()?;

        let display_str = if !output.status.success() {
            error!("Failed to get hexdump for key {key} - Using raw output");
            // 3 chars per byte, 2 for nibble 1 for space
            let mut disp = String::with_capacity(data.len() * 3);
            for &byte in &data {
                write!(disp, "{:x} ", byte)?;
            }
            disp
        } else {
            String::from_utf8_lossy(&output.stdout).to_string()
        };
        Ok(Self {
            key,
            key_data_raw: data.into_boxed_slice(),
            display_string: display_str,
            action: None,
            exist: None,
        })
    }

    #[instrument(skip_all)]
    fn draw(&mut self, ui: &mut Ui) {
        ui.vertical(|ui| {
            ScrollArea::vertical().show(ui, |ui| {
                ui.add(
                    TextEdit::multiline(&mut self.display_string)
                        .interactive(false)
                        .desired_width(1000.0)
                        .font(TextStyle::Monospace),
                );
            });
            ui.horizontal(|ui| {
                if ui.button("Delete").clicked() {
                    self.action = Some(KeyModalAction::Delete);
                }
                if ui.button("Save as").clicked() {
                    if let Some(path) = rfd::FileDialog::new().save_file() {
                        if let Err(e) = fs::write(&path, &self.key_data_raw) {
                            error!("Failed to save file to {path}: {e}", path = path.display());
                        }
                    }
                }

                if ui.button(self.check_text()).clicked() {
                    self.action = Some(KeyModalAction::Exist);
                }
                if ui.button("Close").clicked() {
                    self.action = Some(KeyModalAction::Close);
                }
            })
        });
    }

    fn check_text(&self) -> String {
        const EXIST: &str = "Exist";
        match self.exist {
            None => EXIST.to_string(),
            Some(true) => format!("{EXIST} \u{2705}"),
            Some(false) => format!("{EXIST} \u{274C}"),
        }
    }
}

fn setup_logging() -> anyhow::Result<()> {
    tracing_subscriber::FmtSubscriber::builder()
        .with_max_level(tracing::Level::DEBUG)
        .with_file(true)
        .with_line_number(true)
        .with_target(false)
        .init();
    Ok(())
}

struct SlmWindow {
    nsid: u32,

    source: ArcSlmHex,
    view: hxy_view::HexEditor,
}

impl SlmWindow {
    #[instrument(skip(ns))]
    fn new(ns: &MemNsHandle, nsid: u32) -> anyhow::Result<Self> {
        info!("Initializing slm window");
        let source = Arc::new(SlmHex(ns.try_get_io()?));
        let mut this = SlmWindow {
            nsid,

            view: hxy_view::HexEditor::new(source.clone()),
            source: ArcSlmHex(source),
        };
        this.view.set_edit_mode(EditMode::Mutable);

        Ok(this)
    }

    #[instrument(skip_all)]
    fn draw(&mut self, ui: &mut Ui) {
        self.handle_input(ui.ctx());

        self.view.view().show(ui);
    }

    fn handle_input(&mut self, ctx: &egui::Context) {
        if ctx.egui_wants_keyboard_input() {
            return;
        }
        let mut filter = self.view.input_filter();
        ctx.input_mut(|i| {
            i.events.retain(|event| {
                let translated = match event {
                    egui::Event::Key {
                        key,
                        pressed: true,
                        modifiers,
                        ..
                    } => translate_key(*key).map(|k| hxy_view::InputEvent::Key {
                        key: k,
                        modifiers: translate_modifiers(*modifiers),
                    }),
                    egui::Event::Text(s) => Some(hxy_view::InputEvent::Text(s.clone())),
                    _ => None,
                };
                match translated {
                    Some(ev) => filter.feed(&ev) == hxy_editor::Disposition::Consumed,
                    None => true,
                }
            });
        });
        for effect in self.view.apply_input(filter.finish()) {
            match effect {
                hxy_editor::Effect::CopyText(text) => ctx.copy_text(text),
            }
        }
    }
}

impl Drop for SlmWindow {
    fn drop(&mut self) {
        let patch = self.view.patch().read().unwrap();
        patch.apply_to(&mut self.source).unwrap();
    }
}

fn translate_modifiers(m: egui::Modifiers) -> hxy_view::Modifiers {
    hxy_view::Modifiers {
        shift: m.shift,
        command: m.command,
        alt: m.alt,
    }
}

fn translate_key(key: egui::Key) -> Option<hxy_view::Key> {
    use egui::Key as K;
    use hxy_view::Key;
    Some(match key {
        K::ArrowLeft => Key::ArrowLeft,
        K::ArrowRight => Key::ArrowRight,
        K::ArrowUp => Key::ArrowUp,
        K::ArrowDown => Key::ArrowDown,
        K::Escape => Key::Escape,
        K::Tab => Key::Tab,
        K::Backspace => Key::Backspace,
        K::Num0 => Key::Digit(0),
        K::Num1 => Key::Digit(1),
        K::Num2 => Key::Digit(2),
        K::Num3 => Key::Digit(3),
        K::Num4 => Key::Digit(4),
        K::Num5 => Key::Digit(5),
        K::Num6 => Key::Digit(6),
        K::Num7 => Key::Digit(7),
        K::Num8 => Key::Digit(8),
        K::Num9 => Key::Digit(9),
        K::A => Key::Letter('a'),
        K::B => Key::Letter('b'),
        K::C => Key::Letter('c'),
        K::D => Key::Letter('d'),
        K::E => Key::Letter('e'),
        K::F => Key::Letter('f'),
        K::G => Key::Letter('g'),
        K::H => Key::Letter('h'),
        K::I => Key::Letter('i'),
        K::J => Key::Letter('j'),
        K::K => Key::Letter('k'),
        K::L => Key::Letter('l'),
        K::M => Key::Letter('m'),
        K::N => Key::Letter('n'),
        K::O => Key::Letter('o'),
        K::P => Key::Letter('p'),
        K::Q => Key::Letter('q'),
        K::R => Key::Letter('r'),
        K::S => Key::Letter('s'),
        K::T => Key::Letter('t'),
        K::U => Key::Letter('u'),
        K::V => Key::Letter('v'),
        K::W => Key::Letter('w'),
        K::X => Key::Letter('x'),
        K::Y => Key::Letter('y'),
        K::Z => Key::Letter('z'),
        _ => return None,
    })
}

struct SlmHex(MemOwnedIo);

impl HexSource for SlmHex {
    fn len(&self) -> ByteLen {
        ByteLen::new(self.0.len())
    }

    #[instrument(skip(self))]
    fn read(&self, range: ByteRange) -> hxy_core::Result<Vec<u8>> {
        let offset = range.as_u64_range().start;
        let Ok(len): Result<u32, _> = range.len().0.try_into() else {
            return Err(hxy_core::Error::InvalidRange {
                start: range.end(),
                end: range.end(),
            });
        };

        // aligns down to 4
        let preamble_start = offset
            // 3 to deliberately misalign an aligned value. So we *always* get aligned up
            .overflowing_sub(3)
            .0
            .checked_next_multiple_of(4)
            .unwrap_or(0); // On overflow the result is always 0
        let preamble_len = (offset - preamble_start) as u32;
        // Align op size to 4
        let aligned_len = (preamble_len + len).next_multiple_of(4);

        info!(
            "Realigned op to {preamble_start:#x}..{:#x}",
            aligned_len as u64 + preamble_start
        );

        let mut out_buff = vec![0; aligned_len as usize];

        match self.0.read(preamble_start, &mut out_buff) {
            Ok(()) if (offset | len as u64) & 3 == 0 => Ok(out_buff),
            Ok(()) => {
                out_buff.drain(..preamble_len as usize);
                assert!(out_buff.len() >= len as usize);
                out_buff.resize(len as usize, 0);
                Ok(out_buff)
            }
            Err(e) => {
                error!("{e}");
                Err(hxy_core::Error::Io {
                    range,
                    source: std::io::Error::new(ErrorKind::InvalidData, e),
                })
            }
        }
    }
}

#[derive(Clone)]
struct ArcSlmHex(Arc<SlmHex>);

impl suture::target::PatchTarget for ArcSlmHex {
    type Error = PatchError;

    #[instrument(skip(self, new_bytes), fields(new_len = new_bytes.len()))]
    fn splice_at(
        &mut self,
        offset: u64,
        old_len: u64,
        new_bytes: &[u8],
    ) -> Result<(), Self::Error> {
        if old_len != new_bytes.len() as u64 {
            error!("Attempted to modify len");
            return Err(anyhow!("Attempted to modify len").into());
        }
        if new_bytes.len() > u32::MAX as usize {
            error!("Operation too large")
        }

        // aligns down to 4
        let preamble_start = offset
            .overflowing_sub(3)
            .0
            .checked_next_multiple_of(4)
            .unwrap_or(0); // On overflow the result is always 0
        let preamble_len = (offset - preamble_start) as u32;
        // Align op size to 4
        let aligned_len = (preamble_len + new_bytes.len() as u32).next_multiple_of(4);

        let mut buff = vec![0; aligned_len as usize];
        self.0.0.read(preamble_start, &mut buff)?;

        buff[preamble_len as usize..preamble_len as usize + new_bytes.len()]
            .copy_from_slice(new_bytes);
        self.0.0.write(preamble_start, &mut buff)?;
        Ok(())
    }
}

#[derive(Debug)]
struct PatchError(anyhow::Error);

impl Display for PatchError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl Error for PatchError {}

impl From<anyhow::Error> for PatchError {
    fn from(e: anyhow::Error) -> Self {
        Self(e)
    }
}

struct ComputeNsWindow {
    ns_handle: nvmetool::nvme::compute::OwnedComputeNsHandle,
    nsid: u32,

    target_pnid: u16,
    memory_range_string: String,

    cparm1_text: String,
    cparm2_text: String,

    rc_modal_text: Option<String>,
}

#[derive(Debug, PartialEq, Copy, Clone)]
enum ProgramDataType {
    None,
    File,
    String,
}

impl ComputeNsWindow {
    fn new(ns_handle: NsHandle) -> anyhow::Result<Self> {
        let nsid = ns_handle.nsid();
        let Ok(CommandSetHandle::Compute(handle)) = ns_handle.into_cmd_set_handle() else {
            bail!("Invalid command set type: Expected Compute")
        };

        let owned = handle.try_get_owned()?;
        Ok(Self {
            ns_handle: owned,
            nsid,
            target_pnid: 0,
            memory_range_string: String::new(),
            cparm1_text: String::new(),
            cparm2_text: String::new(),
            rc_modal_text: None,
        })
    }

    #[instrument(skip_all)]
    fn draw(&mut self, ui: &mut Ui) {
        ui.vertical(|ui| {
            ui.horizontal(|ui| {
                ui.label("program ID");
                ui.add(DragValue::new(&mut self.target_pnid));
            });

            ui.horizontal(|ui| {
                ui.label("Memory range");
                ui.add(
                    TextEdit::singleline(&mut self.memory_range_string)
                        .hint_text("4->0..+4096, 6->4096..+0x1000"),
                );
            });

            ui.horizontal(|ui| {
                ui.label("CPARM");
                ui.add(
                    TextEdit::singleline(&mut self.cparm1_text)
                        .desired_width(100.0)
                        .hint_text("CPARM1"),
                );
                ui.add(
                    TextEdit::singleline(&mut self.cparm2_text)
                        .desired_width(100.0)
                        .hint_text("CPARM1"),
                );
            });

            if ui.button("Execute").clicked() {
                // The function handles errors itself.
                match self.execute_program() {
                    Ok(()) => {}
                    Err(e) => self.set_error(e),
                }
            }
            ui.separator();

            ui.horizontal(|ui| {
                if ui.button("Activate").clicked() {
                    if let Err(e) = self.activate_program(true) {
                        error!("Failed to activate program: {}", e);
                        self.set_error(e);
                    };
                };
                if ui.button("Deactivate").clicked() {
                    if let Err(e) = self.activate_program(false) {
                        error!("Failed to deactivate program: {}", e);
                        self.set_error(e);
                    };
                };
            });

            if let Some(ref error) = self.rc_modal_text {
                if Modal::new(egui::Id::unique("Command status"))
                    .show(ui, |ui| ui.label(error))
                    .should_close()
                {
                    self.rc_modal_text = None;
                };
            }
        });
    }

    fn set_error(&mut self, err: impl Display) {
        error!("{err}");
        self.rc_modal_text = Some(err.to_string());
    }

    fn activate_program(&mut self, active: bool) -> Result<(), anyhow::Error> {
        self.ns_handle.activate_program(self.target_pnid, active)
    }

    #[instrument(skip_all)]
    fn execute_program(&mut self) -> anyhow::Result<()> {
        let range = match self.parse_mem_range() {
            Ok(mem_range) => mem_range,
            Err((e, pos)) => bail!("{e} in range argument {pos}"),
        };

        let cparm1 = from_auto_radx(&self.cparm1_text)?;
        let cparm2 = from_auto_radx(&self.cparm2_text)?;

        info!("CPARM {cparm1:#x} {cparm2:#x}");

        let s = match self
            .ns_handle
            .execute_command(self.target_pnid, &range, [cparm1, cparm2])
        {
            Ok(rc) => format!("Process completed with code: {rc}"),
            Err(e) => format!("Failed to execute command: {e}"),
        };

        self.rc_modal_text = Some(s);
        Ok(())
    }

    fn parse_mem_range(&self) -> Result<Vec<MemRange>, (anyhow::Error, usize)> {
        let mut v = vec![];

        for (i, arg) in self.memory_range_string.split(',').enumerate() {
            v.push(MemRange::from_str(arg).map_err(|e| (e, i))?);
        }

        Ok(v)
    }
}

fn from_auto_radx(s: &str) -> anyhow::Result<u64, std::num::ParseIntError> {
    let (radx, prefix_len) = match s.len() {
        0 => return Ok(0),
        1..2 => (10, 0),
        2.. => {
            let Ok(prefix): Result<[u8; 2], _> = s.as_bytes()[0..2].try_into() else {
                unreachable!()
            };
            let prefix = [prefix[0] as char, prefix[1] as char];

            match prefix {
                ['0', 'o'] => (8, 2),
                ['0', 'd'] => (10, 2),
                ['0', 'b'] => (2, 2),
                ['0', 'x'] => (16, 2),
                ['0', _] => (8, 1),
                _ => (10, 0),
            }
        }
    };

    u64::from_str_radix(s.split_at(prefix_len).1, radx)
}
