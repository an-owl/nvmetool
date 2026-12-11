use crate::controls::key_into_ctl;
use anyhow::{anyhow, bail};
use eframe::{Frame, NativeOptions};
use egui::load::SizedTexture;
use egui::{ColorImage, DragValue, Event, Id, ImageData, Modal, TextureHandle, TextureOptions, Ui};
use nvmetool::nvme::CommandSetHandle;
use std::fs::File;
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tracing::{Level, debug, error, info, instrument, span, trace, warn};

const DOOM_RESOLUTION: [usize; 2] = [320, 200];
const RESOLUTION_PIX_COUNT: usize = DOOM_RESOLUTION[0] * DOOM_RESOLUTION[1];
const PALETTE_LEN: usize = size_of::<[PixelFormat; 256]>();
const PALETTE_BASE_OFFSET: u64 = 256;

fn main() {
    tracing_subscriber::fmt()
        .with_max_level(Level::DEBUG)
        .init();

    let mut options = NativeOptions::default();
    options.viewport.inner_size = Some(egui::vec2(320.0, 200.0));
    options.viewport.min_inner_size = Some(egui::vec2(320.0, 200.0));
    options.viewport.max_inner_size = Some(egui::vec2(320.0, 200.0));
    eframe::run_native(
        "DOOMtool",
        options,
        Box::new(|cc| Ok(Box::new(MainWindow::new(cc)))),
    )
    .unwrap();
}

struct MainWindow {
    ctx: egui::Context,
    texture: TextureHandle,
    program_thread: Option<JoinHandle<anyhow::Result<u64>>>,
    halt: Arc<AtomicBool>,
    key_tx: std::sync::mpsc::Sender<(u8, bool)>,

    err_string: String,

    controller_path: String,
    mem_cfg_string: String,
    namespace: u32,
    pmid: u16,
    exec: bool,

    ctl: Option<Arc<nvmetool::nvme::NvmeController>>,
    mem_ns: u32,
    mem_offset: u64,
    mem_size: u32,

    screencap: Arc<AtomicBool>,
}

impl MainWindow {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let frame_info = Arc::new(Shared::new());
        let mut rendered_buffer = vec![0; RESOLUTION_PIX_COUNT * 4];
        let (tx, _) = std::sync::mpsc::channel();

        Self {
            ctx: cc.egui_ctx.clone(),
            texture: cc.egui_ctx.load_texture(
                "GameRender",
                frame_info.as_image(&mut rendered_buffer),
                TextureOptions::NEAREST,
            ),
            program_thread: None,
            halt: Arc::new(AtomicBool::new(false)),
            key_tx: tx,
            err_string: String::new(),
            controller_path: String::new(),
            mem_cfg_string: String::new(),
            namespace: 1,
            pmid: 0,
            exec: true,
            ctl: None,
            mem_ns: 0,
            mem_offset: 0,
            mem_size: 0,
            screencap: Arc::new(AtomicBool::new(true)),
        }
    }
}

impl eframe::App for MainWindow {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut Frame) {
        ui.image(SizedTexture::from_handle(&self.texture));

        if self.ctl.is_none() {
            self.show_config(ui)
        }
        if !self.err_string.is_empty() {
            self.show_error(ui)
        }

        ui.ctx().input(|s| {
            for e in &s.events {
                if let Event::Key { key, pressed, .. } = e {
                    if let (egui::Key::P, true) = (key, pressed) {
                        self.screencap.store(true, Ordering::Relaxed);
                    }
                    let Some(key) = key_into_ctl(*key) else {
                        continue;
                    };

                    let _ = self.key_tx.send((key, *pressed)); // Ignore tx errors
                }
            }
        });

        if let Some(ref ctl) = self.program_thread {
            if ctl.is_finished() {
                match self.program_thread.take().unwrap().join() {
                    Ok(Ok(n)) => self.set_error(format!("Program exited with {}", n)),
                    Ok(Err(e)) => self.set_error(e.to_string()),
                    Err(_) => self.set_error("Program thread crashed".to_string()),
                }
                self.cleanup();
            }
        }
    }
}

impl MainWindow {
    fn show_config(&mut self, ui: &mut Ui) {
        if self.ctl.is_none() {
            Modal::new(Id::unique("Config")).show(ui.ctx(), |ui| {
                ui.vertical(|ui| {
                    ui.horizontal(|ui| {
                        ui.label("Controller");
                        ui.text_edit_singleline(&mut self.controller_path);
                    });

                    ui.horizontal(|ui| {
                        ui.label("Namespace");
                        ui.add(DragValue::new(&mut self.namespace).range(1u32..=(u32::MAX - 1)))
                    });

                    ui.horizontal(|ui| {
                        ui.label("Program ID");
                        ui.add(DragValue::new(&mut self.pmid))
                    });

                    ui.horizontal(|ui| {
                        ui.label("Memory ranges");
                        ui.text_edit_singleline(&mut self.mem_cfg_string);
                    });
                    ui.checkbox(&mut self.exec, "Execute program");

                    if ui.button("Start").clicked() {
                        if let Err(e) = self.setup() {
                            error!("{e}");
                            self.err_string = e.to_string();
                        }
                    };
                })
            });
        }
    }

    fn set_error(&mut self, err: String) {
        self.err_string = err;
    }

    fn show_error(&mut self, ui: &mut Ui) {
        if !self.err_string.is_empty() {
            if Modal::new(Id::unique("Error"))
                .show(ui.ctx(), |ui| ui.label(&self.err_string))
                .should_close()
            {
                self.err_string.clear();
            }
        }
    }

    #[instrument(skip_all, fields(path = self.controller_path, ns = self.namespace, pnid = self.pmid))]
    fn setup(&mut self) -> anyhow::Result<()> {
        info!("Opening controller");

        let mut ctl = match nvmetool::nvme::NvmeController::new(&self.controller_path) {
            Ok(ctl) => ctl,
            Err(e) => {
                error!("Failed {e}");
                bail!("Got {e} when opening controller")
            }
        };

        trace!("Updating namespaces");
        ctl.ns_fetch()?;

        self.ctl = Some(Arc::new(ctl));
        trace!("Fetching namespace");
        let Some(ns) = self.ctl.as_ref().unwrap().ns_handle(self.namespace) else {
            bail!("No such namespace");
        };

        let compute = match ns.into_cmd_set_handle() {
            Ok(CommandSetHandle::Compute(e)) => e,
            Ok(_) => bail!("Namespace is not a compute namespace"),
            Err(_) => bail!("Failed to cast to command set handle"),
        };

        let mut compute = compute.try_get_owned()?;

        info!("Activating program");
        let _ = compute
            .activate_program(self.pmid, true)
            .inspect_err(|e| warn!("Failed to activate program {e} - Starting anyway"));
        let range = nvmetool::nvme::compute::MemRange::from_str(&self.mem_cfg_string)
            .inspect_err(|e| error!("Failed to parse mem range: {}", e))?;

        self.mem_offset = range.offset();
        self.mem_size = range.size();
        self.mem_ns = range.namespace();

        let pmid = self.pmid;

        if self.exec {
            self.program_thread = Some(thread::spawn(move || {
                let span = span!(Level::INFO, "Compute thread");
                let e = span.enter();
                let rc = compute.execute_command(pmid, &[range], [0, 0]);
                match &rc {
                    Ok(c) => info!("Program exited with: {c}"),
                    Err(e) => info!("Failed to run program: {e}"),
                }
                drop(e);
                rc
            }));
        };
        self.halt.store(false, Ordering::Relaxed);

        self.frame_get_thread()?;
        self.send_key_thread()?;

        Ok(())
    }

    fn cleanup(&mut self) {
        info!("Cleaning up session");
        self.halt.store(true, Ordering::Relaxed);

        self.ctl = None;
        let (tx, _) = std::sync::mpsc::channel();
        self.key_tx = tx; // close the channel, should kill the tx worker thread
    }

    fn frame_get_thread(&self) -> anyhow::Result<JoinHandle<()>> {
        let ctl = self
            .ctl
            .as_ref()
            .cloned()
            .ok_or(anyhow!("Controller not loaded"))?;
        let ns = self.mem_ns;
        let offset = self.mem_offset;
        let term = self.halt.clone();
        let mut shared = Shared::new();
        let mut texture = self.texture.clone();
        let ctx = self.ctx.clone();
        let screehshot = self.screencap.clone();

        let j = thread::spawn(move || {
            // This reflects the size of the target memory buffer
            debug!("Using fetch buffer {PALETTE_LEN} + {RESOLUTION_PIX_COUNT}");
            let mut fetch_buffer = vec![0u8; PALETTE_LEN + RESOLUTION_PIX_COUNT];
            let mut rgba = vec![];

            let span = span!(Level::INFO, "Fetch frame");
            let _entered = span.enter();
            loop {
                if term.load(Ordering::Relaxed) {
                    info!("Frame thread terminating");
                    break;
                }

                let start = Instant::now();
                if let Some(ns) = ctl.ns_handle(ns) {
                    if let Ok(CommandSetHandle::SubsysLocalMemory(ns)) = ns.into_cmd_set_handle() {
                        match ns.read(PALETTE_BASE_OFFSET + offset, &mut fetch_buffer) {
                            Ok(()) => {}
                            Err(e) => {
                                error!("Failed to read frame: {e}");
                                break;
                            }
                        }

                        shared.update_from_frame(&fetch_buffer);

                        let image = shared.as_image(&mut rgba);
                        texture.set(ImageData::Color(Arc::new(image)), TextureOptions::NEAREST);

                        if let Ok(_) = screehshot.compare_exchange(
                            true,
                            false,
                            Ordering::Relaxed,
                            Ordering::Relaxed,
                        ) {
                            screendump(&rgba);
                        };

                        ctx.request_repaint();
                        let cmd_time = start.elapsed();
                        debug!("Command time {}", cmd_time.as_millis());

                        // Sleep thread so we don't attempt to exhaust something.
                        if let Some(sleep) = Duration::from_millis(3).checked_sub(cmd_time) {
                            debug!("Frame yield");
                            thread::sleep(sleep)
                        }
                    } else {
                        error!("Namespace is not SLM");
                        break;
                    }
                } else {
                    error!("No such namespace");
                    break;
                }
            }
        });

        Ok(j)
    }

    fn send_key_thread(&mut self) -> anyhow::Result<JoinHandle<()>> {
        let ctl = self
            .ctl
            .as_ref()
            .cloned()
            .ok_or(anyhow!("Controller not loaded"))?;
        let ns = self.mem_ns;
        let offset = self.mem_offset;
        let term = self.halt.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        self.key_tx = tx;

        let j = thread::spawn(move || {
            let span = span!(Level::INFO, "Input thread", mem_ns = ns);
            let _entered = span.enter();
            let mut control_buffer = vec![0u8; 32];

            let span = span!(Level::INFO, "Input thread mainloop");
            let _entered = span.enter();
            if let Some(ns) = ctl.ns_handle(ns) {
                if let Ok(CommandSetHandle::SubsysLocalMemory(ns)) = ns.into_cmd_set_handle() {
                    let span = span!(Level::INFO, "Input thread mainloop");
                    let _entered = span.enter();

                    loop {
                        let Ok((key, state)) = rx.recv() else {
                            warn!("Control RX queue closed");
                            break;
                        };

                        debug!("Key {key:#x} set to {state}");

                        let key_index = key / 8;
                        let bit = key % 8;

                        debug!("byte {key_index} bit {bit}");

                        if state {
                            control_buffer[key_index as usize] |= 1 << bit
                        } else {
                            control_buffer[key_index as usize] &= !(1 << bit)
                        }

                        debug!(
                            "Byte {key_index}: {:#x}",
                            control_buffer[key_index as usize]
                        );

                        if term.load(Ordering::Relaxed) {
                            info!("Terminated");
                            break;
                        };

                        match ns.write(offset, &mut control_buffer) {
                            Ok(_) => {}
                            Err(e) => {
                                error!("Failed to write control buffer: {e}");
                                break;
                            }
                        }
                    }
                } else {
                    error!("Namespace is not SLM");
                }
            } else {
                error!("No such namespace");
            }
            warn!("Exited frame fetch");
        });

        Ok(j)
    }
}

#[instrument(skip_all)]
fn screendump(frame: &[u8]) {
    let mut f = File::create("screenshot.ppm").unwrap();

    f.write_all(b"P6 320 200 255\n").unwrap();
    for i in frame.chunks(4) {
        f.write_all(&i[..3]).unwrap();
    }
    info!("Dumped screen to 'screenshot.ppm'")
}

struct Shared {
    palette: Box<[PixelFormat; 256]>,
    raw_frame: Vec<u8>,
}

impl Shared {
    fn new() -> Self {
        Self {
            palette: Box::new([PixelFormat::default(); 256]),
            raw_frame: vec![0; DOOM_RESOLUTION[0] * DOOM_RESOLUTION[1]],
        }
    }

    fn update_from_frame(&mut self, frame: &[u8]) {
        PixelFormat::write_bytes(&mut *self.palette, &frame[..PALETTE_LEN]);
        self.raw_frame.copy_from_slice(&frame[PALETTE_LEN..]);
    }

    /// Renders a new [ColorImage] from the raw framebuffer.
    #[instrument(skip_all)]
    fn as_image(&self, rgba: &mut Vec<u8>) -> ColorImage {
        rgba.clear();
        rgba.reserve(RESOLUTION_PIX_COUNT * 4);

        for i in &self.raw_frame {
            let pix = self.palette[*i as usize].to_rgba();
            rgba.extend_from_slice(&pix);
        }

        ColorImage::from_rgba_unmultiplied(DOOM_RESOLUTION, &rgba)
    }
}

#[repr(C, packed)]
#[derive(Debug, Copy, Clone, Default)]
struct PixelFormat {
    red: u8,
    green: u8,
    blue: u8,
}

impl PixelFormat {
    fn to_rgba(self) -> [u8; 4] {
        [self.red, self.green, self.blue, 255]
    }

    fn write_bytes(this: &mut [Self], mut bytes: &[u8]) {
        for i in this {
            *i = Self {
                red: bytes[0],
                green: bytes[1],
                blue: bytes[2],
            };

            bytes = &bytes[3..];
        }
    }
}

mod controls {
    use egui::Key;

    pub(super) fn key_into_ctl(key: Key) -> Option<u8> {
        match key {
            Key::Space => Some(KEY_SPACE),
            Key::ArrowRight => Some(KEY_RIGHTARROW),
            Key::ArrowLeft => Some(KEY_LEFTARROW),
            Key::ArrowUp => Some(KEY_UPARROW),
            Key::ArrowDown => Some(KEY_DOWNARROW),
            Key::Escape => Some(KEY_ESCAPE),
            Key::Enter => Some(KEY_ENTER),
            Key::Tab => Some(KEY_TAB),
            Key::Backspace => Some(KEY_BACKSPACE),
            Key::F1 => Some(KEY_F1),
            Key::F2 => Some(KEY_F2),
            Key::F3 => Some(KEY_F3),
            Key::F4 => Some(KEY_F4),
            Key::F5 => Some(KEY_F5),
            Key::F6 => Some(KEY_F6),
            Key::F7 => Some(KEY_F7),
            Key::F8 => Some(KEY_F8),
            Key::F9 => Some(KEY_F9),
            Key::F10 => Some(KEY_F10),
            Key::F11 => Some(KEY_F11),
            Key::F12 => Some(KEY_F12),
            Key::Equals => Some(KEY_EQUALS),
            Key::Minus => Some(KEY_MINUS),
            Key::Pause => Some(KEY_PAUSE),
            Key::ShiftRight => Some(KEY_RSHIFT),
            Key::ControlRight | Key::ControlLeft => Some(KEY_RCTRL),
            Key::AltRight | Key::AltLeft => Some(KEY_RALT),
            k => {
                if k.name().len() == 1 {
                    let Some(a) = k.name().chars().next() else {
                        unreachable!()
                    };
                    if ASCII_RANGE.contains(&(a as u8)) {
                        return Some(a.to_ascii_lowercase() as u8);
                    }
                }
                None
            }
        }
    }

    const ASCII_RANGE: std::ops::Range<u8> = b' '..b'~';
    const KEY_SPACE: u8 = 0x20;
    const KEY_RIGHTARROW: u8 = 0xae;
    const KEY_LEFTARROW: u8 = 0xac;
    const KEY_UPARROW: u8 = 0xad;
    const KEY_DOWNARROW: u8 = 0xaf;
    const KEY_ESCAPE: u8 = 27;
    const KEY_ENTER: u8 = 13;
    const KEY_TAB: u8 = 9;
    const KEY_F1: u8 = 0x80 + 0x3b;
    const KEY_F2: u8 = 0x80 + 0x3c;
    const KEY_F3: u8 = 0x80 + 0x3d;
    const KEY_F4: u8 = 0x80 + 0x3e;
    const KEY_F5: u8 = 0x80 + 0x3f;
    const KEY_F6: u8 = 0x80 + 0x40;
    const KEY_F7: u8 = 0x80 + 0x41;
    const KEY_F8: u8 = 0x80 + 0x42;
    const KEY_F9: u8 = 0x80 + 0x43;
    const KEY_F10: u8 = 0x80 + 0x44;
    const KEY_F11: u8 = 0x80 + 0x57;
    const KEY_F12: u8 = 0x80 + 0x58;
    const KEY_BACKSPACE: u8 = 127;
    const KEY_PAUSE: u8 = 0xff;
    const KEY_EQUALS: u8 = 0x3d;
    const KEY_MINUS: u8 = 0x2d;
    const KEY_RSHIFT: u8 = 0x80 + 0x36;
    const KEY_RCTRL: u8 = 0x80 + 0x1d;
    const KEY_RALT: u8 = 0x80 + 0x38;
}
