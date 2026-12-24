//! Screensavers compiled to WebAssembly.
//!
//! A module is given nothing to import, so all it can do is fill its own
//! memory with pixels. What is left for it to do wrong is to run forever, ask
//! for too much memory or hand back nonsense, and each of those is an error
//! here rather than a hang or a crash.

use std::{fs::File, io::Read, path::Path, thread, time::Duration};

use wasmtime::{
    Config, Engine, Instance, Memory, Result, Store, StoreLimits, StoreLimitsBuilder, TypedFunc,
    WasmParams, WasmResults, bail, ensure, error::Context,
};

pub const MAX_FILE: u64 = 16 << 20;
pub const MAX_MEMORY: usize = 64 << 20;
pub const MAX_PIXELS: i32 = 1280 * 720;
const MAX_BUFFER_PIXELS: i32 = 1920 * 1080;
const MAX_BRANDING: usize = 64 << 10;

const TICK: Duration = Duration::from_millis(100);
const LOAD_TICKS: u64 = 30;
const FRAME_TICKS: u64 = 10;

/// The theme's colors in the order a module finds them, with a stand-in for each.
pub const COLORS: [(&str, u32); 12] = [
    ("background", 0x1a1b26),
    ("foreground", 0xc0caf5),
    ("accent", 0x7aa2f7),
    ("muted", 0x565f89),
    ("red", 0xf7768e),
    ("yellow", 0xe0af68),
    ("green", 0x9ece6a),
    ("cyan", 0x7dcfff),
    ("blue", 0x7aa2f7),
    ("magenta", 0xbb9af7),
    ("orange", 0xff9e64),
    ("brown", 0xc4a07a),
];

/// Reads the lines `omarchy-theme-color --all` prints: a name, a tab, a color.
pub fn parse_colors(text: &str) -> [u32; COLORS.len()] {
    COLORS.map(|(name, default)| {
        text.lines()
            .filter_map(|line| line.split_once('\t'))
            .find(|(key, _)| *key == name)
            .and_then(|(_, value)| value.trim().strip_prefix('#'))
            .filter(|value| value.len() == 6)
            .and_then(|value| u32::from_str_radix(value, 16).ok())
            .unwrap_or(default)
    })
}

/// A compiled module, from which each display gets an instance of its own.
#[derive(Clone)]
pub struct Module {
    module: wasmtime::Module,
    colors: [u32; COLORS.len()],
    branding: String,
}

impl Module {
    pub fn load(path: &Path, colors: &str, branding: &str) -> Result<Self> {
        let metadata = path
            .metadata()
            .with_context(|| format!("cannot read {}", path.display()))?;
        ensure!(metadata.is_file(), "{} is not a file", path.display());
        let mut bytes = Vec::new();
        File::open(path)
            .and_then(|file| file.take(MAX_FILE + 1).read_to_end(&mut bytes))
            .with_context(|| format!("cannot read {}", path.display()))?;
        ensure!(
            bytes.len() as u64 <= MAX_FILE,
            "the module is larger than {} MB",
            MAX_FILE >> 20
        );
        Self::compile(&bytes, colors, branding)
    }

    pub fn compile(bytes: &[u8], colors: &str, branding: &str) -> Result<Self> {
        let mut config = Config::new();
        config.epoch_interruption(true);
        let engine = Engine::new(&config)?;
        let module = wasmtime::Module::new(&engine, bytes).context("not a usable module")?;
        if let Some(import) = module.imports().next() {
            bail!(
                "the module imports {}.{}, and a screensaver may import nothing",
                import.module(),
                import.name()
            );
        }

        let clock = engine.weak();
        thread::spawn(move || {
            while let Some(engine) = clock.upgrade() {
                engine.increment_epoch();
                drop(engine);
                thread::sleep(TICK);
            }
        });

        let mut end = branding.len().min(MAX_BRANDING);
        while !branding.is_char_boundary(end) {
            end -= 1;
        }
        Ok(Self {
            module,
            colors: parse_colors(colors),
            branding: branding[..end].to_owned(),
        })
    }

    /// Makes the module ready to draw on a display of this many pixels.
    pub fn start(&self, display: (i32, i32), seed: i32) -> Result<Player> {
        let limits = StoreLimitsBuilder::new()
            .memory_size(MAX_MEMORY)
            .table_elements(100_000)
            .memories(1)
            .trap_on_grow_failure(true)
            .build();
        let mut store = Store::new(self.module.engine(), limits);
        store.limiter(|limits| limits);
        store.set_epoch_deadline(LOAD_TICKS);

        let instance = Instance::new(&mut store, &self.module, &[]).context("starting it")?;
        let memory = instance
            .get_memory(&mut store, "memory")
            .context("the module does not export its memory")?;
        let init = export::<(i32, i32, i32), ()>(&instance, &mut store, "init")?
            .context("the module does not export init")?;
        let frame = export::<i32, i32>(&instance, &mut store, "frame")?
            .context("the module does not export frame")?;

        let mut ask = |name: &str, default: i32| -> Result<i32> {
            match export::<(), i32>(&instance, &mut store, name)? {
                Some(function) => function
                    .call(&mut store, ())
                    .with_context(|| name.to_owned()),
                None => Ok(default),
            }
        };
        let (width, height) = pixel_size(display, ask("size", 360)?);
        let fps = ask("fps", 30)?.clamp(1, 60);

        if let Some(colors) = export::<(), i32>(&instance, &mut store, "colors")? {
            let at = colors.call(&mut store, ()).context("colors")?;
            let bytes: Vec<u8> = self.colors.iter().flat_map(|c| c.to_le_bytes()).collect();
            memory
                .write(&mut store, at as u32 as usize, &bytes)
                .context("colors points outside the module's memory")?;
        }
        if let Some(branding) = export::<i32, i32>(&instance, &mut store, "branding")? {
            let at = branding
                .call(&mut store, self.branding.len() as i32)
                .context("branding")?;
            // A null pointer is a module with no room for a text this long.
            if at != 0 {
                memory
                    .write(&mut store, at as u32 as usize, self.branding.as_bytes())
                    .context("branding points outside the module's memory")?;
            }
        }
        init.call(&mut store, (width, height, seed))
            .context("init")?;

        Ok(Player {
            store,
            memory,
            frame,
            width,
            height,
            fps,
        })
    }
}

fn export<Params: WasmParams, Results: WasmResults>(
    instance: &Instance,
    store: &mut Store<StoreLimits>,
    name: &str,
) -> Result<Option<TypedFunc<Params, Results>>> {
    match instance.get_func(&mut *store, name) {
        Some(function) => {
            Ok(Some(function.typed(&*store).with_context(|| {
                format!("{name} does not take or return what it should")
            })?))
        }
        None => Ok(None),
    }
}

/// One instance of a module, drawing for one display.
pub struct Player {
    store: Store<StoreLimits>,
    memory: Memory,
    frame: TypedFunc<i32, i32>,
    pub width: i32,
    pub height: i32,
    pub fps: i32,
}

impl Player {
    /// Draws the picture for a moment, as rows of 0x00RRGGBB.
    pub fn frame(&mut self, milliseconds: i32) -> Result<Vec<u32>> {
        self.store.set_epoch_deadline(FRAME_TICKS);
        let at = self
            .frame
            .call(&mut self.store, milliseconds)
            .context("frame")? as u32 as usize;
        let length = (self.width * self.height) as usize * 4;
        let bytes = self
            .memory
            .data(&self.store)
            .get(at..at + length)
            .context("frame points outside the module's memory")?;
        Ok(bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|pixel| u32::from_le_bytes(*pixel) & 0xff_ffff)
            .collect())
    }
}

/// The size a module draws at: `size` pixels along the display's shorter side,
/// and as many along the other as keep them square.
pub fn pixel_size(display: (i32, i32), size: i32) -> (i32, i32) {
    let (width, height) = (display.0.max(1), display.1.max(1));
    let (short, long) = (width.min(height), width.max(height));
    let ratio = f64::from(long) / f64::from(short);
    let most = (f64::from(MAX_PIXELS) / ratio).sqrt() as i32;
    let short = size.clamp(60, 720).min(short).min(most).max(1);
    let long = ((f64::from(short) * ratio).round() as i32).min(MAX_PIXELS / short);
    if width < height {
        (short, long)
    } else {
        (long, short)
    }
}

/// How many times each pixel is repeated both ways before the compositor
/// stretches the rest of the way, which softens only the pixels' edges.
pub fn enlargement(display: (i32, i32), pixels: (i32, i32)) -> i32 {
    let fits = (display.0 / pixels.0).min(display.1 / pixels.1);
    let affordable = (MAX_BUFFER_PIXELS / (pixels.0 * pixels.1)).isqrt();
    fits.min(affordable).max(1)
}

/// Writes a picture into a buffer `times` as wide and as high.
pub fn enlarge(picture: &[u32], width: i32, times: i32, buffer: &mut [u8]) {
    let (width, times) = (width as usize, times as usize);
    let stride = width * times * 4;
    for (row, rows) in picture
        .chunks_exact(width)
        .zip(buffer.chunks_exact_mut(stride * times))
    {
        let (first, others) = rows.split_at_mut(stride);
        for (pixel, block) in row.iter().zip(first.chunks_exact_mut(times * 4)) {
            for copy in block.as_chunks_mut::<4>().0 {
                *copy = pixel.to_le_bytes();
            }
        }
        for other in others.chunks_exact_mut(stride) {
            other.copy_from_slice(first);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    const DISPLAY: (i32, i32) = (320, 180);

    fn compile(wat: &str) -> Result<Module> {
        Module::compile(&wat::parse_str(wat).unwrap(), "", "")
    }

    /// A module that draws a page of zeros, but for what is swapped in.
    fn module(memory: &str, init: &str, frame: &str) -> Result<Module> {
        compile(&format!(
            r#"(module (memory (export "memory") {memory})
                 (func (export "init") (param i32 i32 i32) {init})
                 (func (export "frame") (param i32) (result i32) {frame}))"#
        ))
    }

    fn error<T>(result: Result<T>) -> String {
        format!("{:#}", result.err().expect("it should have failed"))
    }

    #[test]
    fn draws_what_the_module_draws() {
        let module = module(
            "8",
            "(i32.store (i32.const 1024) (i32.const 0xff123456))",
            "(i32.store (i32.const 1028) (local.get 0)) (i32.const 1024)",
        )
        .unwrap();
        let mut player = module.start(DISPLAY, 1).unwrap();
        assert_eq!((player.width, player.height, player.fps), (320, 180, 30));
        let picture = player.frame(77).unwrap();
        assert_eq!(picture.len(), 320 * 180);
        assert_eq!(picture[..3], [0x123456, 77, 0]);
    }

    #[test]
    fn hands_over_the_size_colors_and_branding() {
        let module = Module::compile(
            &wat::parse_str(
                r#"(module (memory (export "memory") 8)
                     (func (export "size") (result i32) (i32.const 90))
                     (func (export "fps") (result i32) (i32.const 500))
                     (func (export "colors") (result i32) (i32.const 4096))
                     (func (export "branding") (param i32) (result i32)
                       (i32.store (i32.const 4144) (local.get 0)) (i32.const 4148))
                     (func (export "init") (param i32 i32 i32)
                       (i32.store (i32.const 4152) (local.get 0)))
                     (func (export "frame") (param i32) (result i32) (i32.const 4096)))"#,
            )
            .unwrap(),
            "accent\t#010203\nbackground\t#0a0b0c\nred\tnonsense\n",
            "abcd",
        )
        .unwrap();
        let mut player = module.start((1920, 1080), 1).unwrap();
        assert_eq!((player.width, player.height, player.fps), (160, 90, 60));
        let picture = player.frame(0).unwrap();
        assert_eq!(picture[0], 0x0a0b0c);
        assert_eq!(picture[2], 0x010203);
        assert_eq!(picture[4], 0xf7768e);
        assert_eq!(picture[12], 4);
        assert_eq!(picture[13], u32::from_le_bytes(*b"abcd") & 0xff_ffff);
        assert_eq!(picture[14], 160);
    }

    #[test]
    fn refuses_a_module_that_imports() {
        let imports = compile(r#"(module (import "wasi_snapshot_preview1" "fd_write" (func)))"#);
        assert!(error(imports).contains("wasi_snapshot_preview1.fd_write"));
    }

    #[test]
    fn refuses_what_is_not_a_screensaver() {
        assert!(Module::compile(b"not wasm", "", "").is_err());
        let empty = compile(r#"(module (memory (export "memory") 1))"#).unwrap();
        assert!(error(empty.start(DISPLAY, 1)).contains("export init"));
        let odd = compile(
            r#"(module (memory (export "memory") 1)
                 (func (export "init") (param f32)) (func (export "frame")))"#,
        )
        .unwrap();
        assert!(error(odd.start(DISPLAY, 1)).contains("init does not take"));
    }

    #[test]
    fn stops_a_loop_that_never_ends() {
        let start = Instant::now();
        let init = module("8", "(loop (br 0))", "(i32.const 0)").unwrap();
        assert!(init.start(DISPLAY, 1).is_err());

        let frame = module("8", "", "(loop (br 0)) (i32.const 0)").unwrap();
        let mut player = frame.start(DISPLAY, 1).unwrap();
        assert!(player.frame(0).is_err());
        assert!(start.elapsed() < Duration::from_secs(8));
    }

    #[test]
    fn refuses_a_picture_outside_its_memory() {
        for at in ["-1", "2147483647", "400000"] {
            let module = module("8", "", &format!("(i32.const {at})")).unwrap();
            let mut player = module.start(DISPLAY, 1).unwrap();
            assert!(error(player.frame(0)).contains("outside"), "{at}");
        }
    }

    #[test]
    fn limits_its_memory() {
        // 2000 pages are 125 MB.
        let large = module("2000", "", "(i32.const 0)").unwrap();
        assert!(large.start(DISPLAY, 1).is_err());
        let grows = module(
            "8",
            "(drop (memory.grow (i32.const 2000)))",
            "(i32.const 0)",
        )
        .unwrap();
        assert!(grows.start(DISPLAY, 1).is_err());
    }

    #[test]
    fn survives_endless_recursion() {
        let module = compile(
            r#"(module (memory (export "memory") 8)
                 (func $again (call $again))
                 (func (export "init") (param i32 i32 i32) (call $again))
                 (func (export "frame") (param i32) (result i32) (i32.const 0)))"#,
        )
        .unwrap();
        assert!(module.start(DISPLAY, 1).is_err());
    }

    #[test]
    fn keeps_pixels_square_and_few() {
        assert_eq!(pixel_size((3840, 2160), 270), (480, 270));
        assert_eq!(pixel_size((1080, 1920), 270), (270, 480));
        assert_eq!(pixel_size((1920, 1080), 0), (107, 60));
        assert_eq!(pixel_size((40, 20), 360), (40, 20));
        for display in [
            (5120, 1440),
            (3840, 2160),
            (100, 9000),
            (1, 1),
            (100_000, 1),
        ] {
            let (width, height) = pixel_size(display, i32::MAX);
            assert!(width >= 1 && height >= 1 && width * height <= MAX_PIXELS);
            assert!(enlargement(display, (width, height)) >= 1);
        }
        assert_eq!(enlargement((3840, 2160), (480, 270)), 4);
        assert_eq!(enlargement((1280, 720), (480, 270)), 2);
    }

    #[test]
    fn repeats_pixels_both_ways() {
        let mut buffer = [0; 4 * 2 * 4];
        enlarge(&[1, 2], 2, 2, &mut buffer);
        let pixels: Vec<u8> = buffer.iter().copied().step_by(4).collect();
        assert_eq!(pixels, [1, 1, 2, 2, 1, 1, 2, 2]);
    }
}
