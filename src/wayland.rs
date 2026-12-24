use std::{
    num::NonZeroU32,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow};
use signal_hook::{
    consts::{SIGHUP, SIGINT, SIGQUIT, SIGTERM},
    flag,
};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, FrameCallbackData, Region},
    delegate_registry,
    dispatch2::Dispatch2,
    output::{OutputHandler, OutputState},
    reexports::{
        calloop::{EventLoop, channel},
        calloop_wayland_source::WaylandSource,
        protocols::wp::viewporter::client::{
            wp_viewport::{self, WpViewport},
            wp_viewporter::{self, WpViewporter},
        },
    },
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        Capability, SeatHandler, SeatState,
        keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers, RawModifiers},
        pointer::{AxisScroll, PointerEvent, PointerEventKind, PointerHandler},
    },
    shell::{
        WaylandSurface,
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
    },
    shm::{
        Shm, ShmHandler,
        slot::{Buffer, SlotPool},
    },
};
use wayland_client::{
    Connection, QueueHandle,
    globals::registry_queue_init,
    protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface},
};

use crate::{
    engine::{Animation, FRAME_RATE},
    module::{self, Module},
    options::Options,
    raster::{Damage, Rasterizer},
    show::{LOAD_LIMIT, Picture, Reply, Worker},
    vt::Cell,
};

const NAMESPACE: &str = "org.omarchy.screensaver";

#[derive(Clone, Copy)]
enum KeyboardTransition {
    FocusLeft,
    KeyPressed,
}

impl KeyboardTransition {
    const fn dismisses(self) -> bool {
        matches!(self, Self::KeyPressed)
    }
}

struct OutputSurface {
    output: wl_output::WlOutput,
    layer: LayerSurface,
    width: i32,
    height: i32,
    scale: i32,
    configured: bool,
    dirty: bool,
    frame_ready: bool,
    buffer: Option<Buffer>,
    buffer_size: (i32, i32),
    rendered_cells: Vec<Cell>,
    rendered_grid: (i32, i32),
    opaque_region: Option<(i32, i32)>,
    worker: Option<Worker>,
    viewport: Option<WpViewport>,
}

impl OutputSurface {
    fn matches(&self, surface: &wl_surface::WlSurface) -> bool {
        self.layer.wl_surface() == surface
    }
}

/// What showing a module takes, in place of the rasterizer and the animation.
struct Gallery {
    module: Module,
    seed: i32,
    viewporter: WpViewporter,
    replies: channel::Sender<Reply>,
    workers: u64,
}

struct NoEvents;

impl Dispatch2<WpViewporter, App> for NoEvents {
    fn event(
        &self,
        _: &mut App,
        _: &WpViewporter,
        _: wp_viewporter::Event,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
    }
}

impl Dispatch2<WpViewport, App> for NoEvents {
    fn event(
        &self,
        _: &mut App,
        _: &WpViewport,
        _: wp_viewport::Event,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
    }
}

struct App {
    registry_state: RegistryState,
    seat_state: SeatState,
    output_state: OutputState,
    compositor: CompositorState,
    layer_shell: LayerShell,
    shm: Shm,
    pool: SlotPool,
    surfaces: Vec<OutputSurface>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<wl_pointer::WlPointer>,
    last_pointer: Option<(f64, f64)>,
    rasterizer: Option<Rasterizer>,
    gallery: Option<Gallery>,
    animation: Option<Animation>,
    input: String,
    options: Options,
    next_engine_tick: Instant,
    next_present: Instant,
    terminated: Arc<AtomicBool>,
    exit: bool,
    failure: Option<anyhow::Error>,
    frames: QueueHandle<Self>,
}

/// Installed before the cursor is hidden, so a signal at any point still runs the cursor guard.
pub fn termination_flag() -> Result<Arc<AtomicBool>> {
    let terminated = Arc::new(AtomicBool::new(false));
    for signal in [SIGINT, SIGTERM, SIGHUP, SIGQUIT] {
        flag::register(signal, Arc::clone(&terminated)).context("installing signal handler")?;
    }
    Ok(terminated)
}

/// Shows the text effects, or the module when one is given, with its seed.
pub fn run(
    input: String,
    options: Options,
    module: Option<(Module, i32)>,
    terminated: Arc<AtomicBool>,
) -> Result<()> {
    let connection = Connection::connect_to_env().context("connecting to Wayland")?;
    let (globals, event_queue) =
        registry_queue_init(&connection).context("reading Wayland globals")?;
    let qh = event_queue.handle();
    let mut event_loop: EventLoop<App> = EventLoop::try_new().context("creating event loop")?;
    WaylandSource::new(connection, event_queue)
        .insert(event_loop.handle())
        .context("registering Wayland event source")?;

    let compositor = CompositorState::bind(&globals, &qh).context("wl_compositor unavailable")?;
    let layer_shell = LayerShell::bind(&globals, &qh).context("wlr-layer-shell unavailable")?;
    let shm = Shm::bind(&globals, &qh).context("wl_shm unavailable")?;
    let pool = SlotPool::new(4, &shm).context("creating shared-memory pool")?;
    let gallery = match module {
        Some((module, seed)) => {
            let viewporter = globals
                .bind(&qh, 1..=1, NoEvents)
                .context("wp_viewporter unavailable")?;
            let (replies, pictures) = channel::channel();
            event_loop
                .handle()
                .insert_source(pictures, |event, _, app: &mut App| {
                    if let channel::Event::Msg(reply) = event {
                        app.hang(reply);
                    }
                })
                .map_err(|error| anyhow!("registering the module: {error}"))?;
            Some(Gallery {
                module,
                seed,
                viewporter,
                replies,
                workers: 0,
            })
        }
        None => None,
    };
    let rasterizer = if gallery.is_none() {
        Some(Rasterizer::load()?)
    } else {
        None
    };
    let now = Instant::now();
    let mut app = App {
        registry_state: RegistryState::new(&globals),
        seat_state: SeatState::new(&globals, &qh),
        output_state: OutputState::new(&globals, &qh),
        compositor,
        layer_shell,
        shm,
        pool,
        surfaces: Vec::new(),
        keyboard: None,
        pointer: None,
        last_pointer: None,
        rasterizer,
        gallery,
        animation: None,
        input,
        options,
        next_engine_tick: now,
        next_present: now,
        terminated,
        exit: false,
        failure: None,
        frames: qh.clone(),
    };

    while !app.exit {
        let timeout = app.until_next_tick();
        event_loop
            .dispatch(timeout, &mut app)
            .context("dispatching Wayland events")?;
        app.tick(&qh);
        if let Some(error) = app.failure.take() {
            return Err(error);
        }
    }
    Ok(())
}

impl App {
    fn add_output(&mut self, output: wl_output::WlOutput, qh: &QueueHandle<Self>) {
        if self.surfaces.iter().any(|surface| surface.output == output) {
            return;
        }
        let wl_surface = self.compositor.create_surface(qh);
        let layer = self.layer_shell.create_layer_surface(
            qh,
            wl_surface,
            Layer::Overlay,
            Some(NAMESPACE),
            Some(&output),
        );
        layer.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
        layer.set_size(0, 0);
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
        let viewport = self
            .gallery
            .as_ref()
            .map(|gallery| gallery.viewporter.get_viewport(layer.wl_surface(), qh, NoEvents));
        layer.commit();
        self.surfaces.push(OutputSurface {
            output,
            layer,
            width: 1,
            height: 1,
            scale: 1,
            configured: false,
            dirty: true,
            frame_ready: true,
            buffer: None,
            buffer_size: (0, 0),
            rendered_cells: Vec::new(),
            rendered_grid: (0, 0),
            opaque_region: None,
            worker: None,
            viewport,
        });
    }

    fn until_next_tick(&self) -> Duration {
        let now = Instant::now();
        if self.gallery.is_none() {
            return self
                .next_engine_tick
                .saturating_duration_since(now)
                .min(Duration::from_millis(8));
        }
        // A picture and a frame callback wake the loop themselves, so what is
        // left is the next picture's turn and a signal, which is polled for.
        self.surfaces
            .iter()
            .filter(|surface| surface.frame_ready)
            .filter_map(|surface| surface.worker.as_ref())
            .filter(|worker| !worker.waiting)
            .map(|worker| worker.due.saturating_duration_since(now))
            .min()
            .unwrap_or(Duration::MAX)
            .min(Duration::from_millis(50))
    }

    /// Asks each display's module for a picture when its turn has come.
    fn tick_gallery(&mut self) {
        let Some(gallery) = &mut self.gallery else {
            return;
        };
        let now = Instant::now();
        for surface in &mut self.surfaces {
            if !surface.configured {
                continue;
            }
            let display = (
                surface.width * surface.scale,
                surface.height * surface.scale,
            );
            if surface
                .worker
                .as_ref()
                .is_none_or(|worker| worker.display != display)
            {
                gallery.workers += 1;
                surface.worker = Some(Worker::start(
                    gallery.module.clone(),
                    gallery.workers,
                    display,
                    gallery.seed.wrapping_add(gallery.workers as i32),
                    gallery.replies.clone(),
                ));
            }
            let worker = surface.worker.as_mut().expect("worker exists");
            if worker.shown.is_none() && now - worker.started > LOAD_LIMIT {
                self.failure = Some(anyhow!("the module drew nothing within five seconds"));
                self.exit = true;
                return;
            }
            if !worker.waiting && surface.frame_ready && now >= worker.due {
                worker.ask();
            }
        }
    }

    /// Puts a picture up on the display it was drawn for.
    fn hang(&mut self, reply: Reply) {
        let displays = self.surfaces.len() as u32;
        // A picture from a display that has gone or changed size has no place.
        let Some(surface) = self.surfaces.iter_mut().find(|surface| {
            surface
                .worker
                .as_ref()
                .is_some_and(|worker| worker.id == reply.worker)
        }) else {
            return;
        };
        let result = reply.picture.and_then(|picture| {
            let worker = surface.worker.as_mut().expect("worker exists");
            worker.waiting = false;
            worker.schedule(picture.period, picture.spent, displays);
            present_picture(&self.compositor, &mut self.pool, surface, &self.frames, picture)
        });
        if let Err(error) = result {
            self.failure = Some(error);
            self.exit = true;
        }
    }

    fn keyboard_transition(&mut self, transition: KeyboardTransition) {
        if transition.dismisses() {
            self.request_dismiss();
        }
    }

    fn request_dismiss(&mut self) {
        self.exit = true;
    }

    fn tick(&mut self, qh: &QueueHandle<Self>) {
        let now = Instant::now();
        if self.terminated.load(Ordering::Relaxed) {
            self.request_dismiss();
            return;
        }
        if self.gallery.is_some() {
            self.tick_gallery();
            return;
        }
        if let Err(error) = self.ensure_animation() {
            self.failure = Some(error);
            self.exit = true;
            return;
        }
        let frame_duration = Duration::from_secs_f64(1.0 / FRAME_RATE as f64);
        let mut catchup = 0;
        while now >= self.next_engine_tick && catchup < 8 {
            if let Some(animation) = &mut self.animation
                && let Err(error) = animation.advance_deferred()
            {
                self.failure = Some(error);
                self.exit = true;
                return;
            }
            self.next_engine_tick += frame_duration;
            catchup += 1;
        }
        if catchup == 8 && now >= self.next_engine_tick {
            self.next_engine_tick = now + frame_duration;
        }
        let presentation_ready = now >= self.next_present
            && self
                .surfaces
                .iter()
                .any(|surface| surface.configured && surface.frame_ready);
        let changed = if presentation_ready {
            match self
                .animation
                .as_mut()
                .expect("animation exists")
                .rasterize_pending()
            {
                Ok(changed) => changed,
                Err(error) => {
                    self.failure = Some(error);
                    self.exit = true;
                    return;
                }
            }
        } else {
            false
        };
        if changed {
            for surface in &mut self.surfaces {
                surface.dirty = true;
            }
        }
        self.present_dirty(qh, false);
    }

    fn ensure_animation(&mut self) -> Result<()> {
        let Some(rasterizer) = &self.rasterizer else {
            return Ok(());
        };
        let Some((cols, rows)) = self
            .surfaces
            .iter()
            .filter(|surface| surface.configured)
            .map(|surface| {
                let (width, height) = (
                    surface.width * surface.scale,
                    surface.height * surface.scale,
                );
                rasterizer.grid_size(width, height, surface.scale)
            })
            .max_by_key(|(cols, rows)| i64::from(*cols) * i64::from(*rows))
        else {
            return Ok(());
        };
        let cols = if self.options.cols > 0 {
            self.options.cols
        } else {
            cols
        };
        let rows = if self.options.rows > 0 {
            self.options.rows
        } else {
            rows
        };
        match &mut self.animation {
            Some(animation) => animation.resize(cols, rows)?,
            None => {
                let mut animation =
                    Animation::new(self.input.clone(), self.options.clone(), cols, rows)?;
                // The overlay is opaque from its first commit, so that commit needs the first frame on it.
                animation.advance()?;
                self.animation = Some(animation);
            }
        }
        Ok(())
    }

    fn present_dirty(&mut self, qh: &QueueHandle<Self>, force: bool) {
        let now = Instant::now();
        if !force && now < self.next_present {
            return;
        }
        let (Some(animation), Some(rasterizer)) = (&self.animation, &mut self.rasterizer) else {
            return;
        };
        let (cells, cols, rows) = (animation.cells(), animation.cols(), animation.rows());
        let mut committed = false;
        for surface in &mut self.surfaces {
            if !surface.configured || !surface.dirty || !surface.frame_ready {
                continue;
            }
            match present_surface(
                &self.compositor,
                &mut self.pool,
                rasterizer,
                surface,
                qh,
                cells,
                cols,
                rows,
            ) {
                Ok(did_commit) => committed |= did_commit,
                Err(error) => {
                    self.failure = Some(error);
                    self.exit = true;
                    return;
                }
            }
        }
        if committed {
            self.next_present = now + Duration::from_secs_f64(1.0 / FRAME_RATE as f64);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn present_surface(
    compositor: &CompositorState,
    pool: &mut SlotPool,
    rasterizer: &mut Rasterizer,
    surface: &mut OutputSurface,
    qh: &QueueHandle<App>,
    cells: &[Cell],
    cols: i32,
    rows: i32,
) -> Result<bool> {
    let width = surface.width * surface.scale;
    let height = surface.height * surface.scale;
    let stride = width * 4;
    if surface.buffer_size != (width, height) {
        surface.buffer = None;
        surface.buffer_size = (width, height);
        surface.rendered_cells.clear();
    }

    let damage = if surface.buffer.is_none() {
        let (buffer, canvas) = pool
            .create_buffer(width, height, stride, wl_shm::Format::Argb8888)
            .context("creating layer buffer")?;
        let damage = raster_surface(rasterizer, surface, canvas, width, height, cells, cols, rows)?;
        buffer
            .attach_to(surface.layer.wl_surface())
            .context("attaching layer buffer")?;
        surface.buffer = Some(buffer);
        damage
    } else {
        let Some(canvas) = pool.canvas(surface.buffer.as_ref().expect("buffer exists")) else {
            return Ok(false);
        };
        let damage = raster_surface(rasterizer, surface, canvas, width, height, cells, cols, rows)?;
        let Some(damage) = damage else {
            surface.dirty = false;
            return Ok(false);
        };
        surface
            .buffer
            .as_ref()
            .expect("buffer exists")
            .attach_to(surface.layer.wl_surface())
            .context("attaching layer buffer")?;
        Some(damage)
    };
    let Some(damage) = damage else {
        surface.dirty = false;
        return Ok(false);
    };
    update_opaque_region(compositor, surface)?;
    surface
        .layer
        .wl_surface()
        .damage_buffer(damage.x, damage.y, damage.width, damage.height);
    surface
        .layer
        .wl_surface()
        .frame(qh, FrameCallbackData(surface.layer.wl_surface().clone()));
    surface.layer.commit();
    surface.dirty = false;
    surface.frame_ready = false;
    Ok(true)
}

fn present_picture(
    compositor: &CompositorState,
    pool: &mut SlotPool,
    surface: &mut OutputSurface,
    qh: &QueueHandle<App>,
    picture: Picture,
) -> Result<()> {
    let worker = surface.worker.as_mut().expect("worker exists");
    if worker.shown.as_ref() == Some(&picture.pixels) {
        return Ok(());
    }
    let times = module::enlargement(worker.display, picture.size);
    let (width, height) = (picture.size.0 * times, picture.size.1 * times);
    let reusable = surface.buffer_size == (width, height)
        && surface
            .buffer
            .as_ref()
            .is_some_and(|buffer| pool.canvas(buffer).is_some());
    if !reusable {
        let (buffer, _) = pool
            .create_buffer(width, height, width * 4, wl_shm::Format::Xrgb8888)
            .context("creating layer buffer")?;
        surface.buffer = Some(buffer);
        surface.buffer_size = (width, height);
    }
    let buffer = surface.buffer.as_ref().expect("buffer exists");
    let canvas = pool.canvas(buffer).context("mapping layer buffer")?;
    module::enlarge(&picture.pixels, picture.size.0, times, canvas);
    worker.shown = Some(picture.pixels);

    let wl_surface = surface.layer.wl_surface();
    buffer
        .attach_to(wl_surface)
        .context("attaching layer buffer")?;
    if let Some(viewport) = &surface.viewport {
        viewport.set_destination(surface.width, surface.height);
    }
    wl_surface.damage_buffer(0, 0, width, height);
    wl_surface.frame(qh, FrameCallbackData(wl_surface.clone()));
    update_opaque_region(compositor, surface)?;
    surface.layer.commit();
    surface.frame_ready = false;
    Ok(())
}

fn update_opaque_region(compositor: &CompositorState, surface: &mut OutputSurface) -> Result<()> {
    let target = Some((surface.width, surface.height));
    if surface.opaque_region == target {
        return Ok(());
    }
    if let Some((width, height)) = target {
        let region = Region::new(compositor).context("creating opaque region")?;
        region.add(0, 0, width, height);
        surface
            .layer
            .wl_surface()
            .set_opaque_region(Some(region.wl_region()));
    } else {
        surface.layer.wl_surface().set_opaque_region(None);
    }
    surface.opaque_region = target;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn raster_surface(
    rasterizer: &mut Rasterizer,
    surface: &mut OutputSurface,
    pixels: &mut [u8],
    width: i32,
    height: i32,
    cells: &[Cell],
    cols: i32,
    rows: i32,
) -> Result<Option<Damage>> {
    let can_update_incrementally = surface.rendered_grid == (cols, rows)
        && surface.rendered_cells.len() == cells.len();
    let damage = if can_update_incrementally {
        rasterizer.render_delta(
            pixels,
            width,
            height,
            cells,
            &surface.rendered_cells,
            cols,
            rows,
            surface.scale,
        )?
    } else {
        rasterizer.render(
            pixels,
            width,
            height,
            cells,
            cols,
            rows,
            surface.scale,
        )?;
        Some(Damage {
            x: 0,
            y: 0,
            width,
            height,
        })
    };
    if damage.is_some() {
        surface.rendered_cells.resize(cells.len(), Cell::default());
        surface.rendered_cells.copy_from_slice(cells);
        surface.rendered_grid = (cols, rows);
    }
    Ok(damage)
}

impl CompositorHandler for App {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        factor: i32,
    ) {
        if let Some(output) = self
            .surfaces
            .iter_mut()
            .find(|candidate| candidate.matches(surface))
        {
            output.scale = factor.max(1);
            // A viewport sizes a module's pictures, whatever the scale.
            if self.gallery.is_none() {
                output.layer.wl_surface().set_buffer_scale(output.scale);
            }
            output.buffer = None;
            output.rendered_cells.clear();
            output.dirty = true;
        }
        if let Err(error) = self.ensure_animation() {
            self.failure = Some(error);
            self.exit = true;
        } else {
            self.present_dirty(qh, true);
        }
    }

    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }

    fn frame(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        _: u32,
    ) {
        if let Some(output) = self
            .surfaces
            .iter_mut()
            .find(|candidate| candidate.matches(surface))
        {
            output.frame_ready = true;
        }
        self.present_dirty(qh, false);
    }

    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, qh: &QueueHandle<Self>, output: wl_output::WlOutput) {
        self.add_output(output, qh);
    }
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        self.surfaces.retain(|surface| {
            let keep = surface.output != output;
            if !keep && let Some(viewport) = &surface.viewport {
                viewport.destroy();
            }
            keep
        });
        if self.surfaces.is_empty() {
            self.exit = true;
        }
    }
}

impl LayerShellHandler for App {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
        self.exit = true;
    }

    fn configure(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _: u32,
    ) {
        let Some(surface) = self
            .surfaces
            .iter_mut()
            .find(|surface| surface.layer.wl_surface() == layer.wl_surface())
        else {
            return;
        };
        surface.width = NonZeroU32::new(configure.new_size.0)
            .map_or(surface.width.max(1), |value| value.get() as i32);
        surface.height = NonZeroU32::new(configure.new_size.1)
            .map_or(surface.height.max(1), |value| value.get() as i32);
        // A module is started again for the size it is given now.
        surface.worker = None;
        surface.configured = true;
        surface.dirty = true;
        surface.frame_ready = true;
        if let Err(error) = self.ensure_animation() {
            self.failure = Some(error);
            self.exit = true;
        } else {
            self.present_dirty(qh, true);
        }
    }
}

impl SeatHandler for App {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }
    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}

    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard && self.keyboard.is_none() {
            match self.seat_state.get_keyboard(qh, &seat, None) {
                Ok(keyboard) => self.keyboard = Some(keyboard),
                Err(error) => self.failure = Some(anyhow!("creating keyboard: {error}")),
            }
        }
        if capability == Capability::Pointer && self.pointer.is_none() {
            match self.seat_state.get_pointer(qh, &seat) {
                Ok(pointer) => self.pointer = Some(pointer),
                Err(error) => self.failure = Some(anyhow!("creating pointer: {error}")),
            }
        }
    }

    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard {
            self.keyboard.take();
        }
        if capability == Capability::Pointer {
            self.pointer.take();
        }
    }
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl KeyboardHandler for App {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
        _: &[u32],
        _: &[Keysym],
    ) {
    }
    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
    ) {
        // Hyprland transfers focus between per-output layer surfaces during startup.
        self.keyboard_transition(KeyboardTransition::FocusLeft);
    }
    fn press_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        _: KeyEvent,
    ) {
        self.keyboard_transition(KeyboardTransition::KeyPressed);
    }
    fn repeat_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        _: KeyEvent,
    ) {
    }
    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        _: KeyEvent,
    ) {
    }
    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        _: Modifiers,
        _: RawModifiers,
        _: u32,
    ) {
    }
}

impl PointerHandler for App {
    fn pointer_frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for event in events {
            if !self
                .surfaces
                .iter()
                .any(|surface| surface.matches(&event.surface))
            {
                continue;
            }
            match event.kind {
                PointerEventKind::Enter { .. } => self.last_pointer = Some(event.position),
                PointerEventKind::Motion { .. } => {
                    if self
                        .last_pointer
                        .is_some_and(|previous| previous != event.position)
                    {
                        self.request_dismiss();
                    }
                    self.last_pointer = Some(event.position);
                }
                PointerEventKind::Press { .. } => self.request_dismiss(),
                PointerEventKind::Axis {
                    horizontal,
                    vertical,
                    ..
                } if scrolled(&horizontal) || scrolled(&vertical) => self.request_dismiss(),
                PointerEventKind::Leave { .. } => self.last_pointer = None,
                PointerEventKind::Release { .. } | PointerEventKind::Axis { .. } => {}
            }
        }
    }
}

// A scroll's closing stop event carries no distance, so only a real scroll counts as input.
fn scrolled(axis: &AxisScroll) -> bool {
    axis.absolute != 0.0 || axis.discrete != 0 || axis.value120 != 0
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

delegate_registry!(App);
impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}
smithay_client_toolkit::delegate_dispatch2!(App);

#[cfg(test)]
mod tests {
    use super::{AxisScroll, KeyboardTransition, scrolled};

    #[test]
    fn only_a_scroll_with_distance_is_user_activity() {
        let stop = AxisScroll {
            stop: true,
            ..AxisScroll::default()
        };
        assert!(!scrolled(&stop));
        assert!(scrolled(&AxisScroll {
            value120: 120,
            ..AxisScroll::default()
        }));
        assert!(scrolled(&AxisScroll {
            absolute: 4.5,
            ..AxisScroll::default()
        }));
    }

    #[test]
    fn output_focus_transfer_is_not_user_activity() {
        assert!(!KeyboardTransition::FocusLeft.dismisses());
        assert!(KeyboardTransition::KeyPressed.dismisses());
    }
}
