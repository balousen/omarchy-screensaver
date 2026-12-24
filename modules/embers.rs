//! Embers: the branding text on fire, in the theme's colors.
//!
//! An example screensaver module. Every flame cools and drifts up from the row
//! below it as it was a frame ago, which is what a module is good for and a
//! shader is not: it remembers. Build it with a Rust that has the
//! wasm32-unknown-unknown target:
//!
//!   rustc --edition 2024 --target wasm32-unknown-unknown --crate-type cdylib \
//!     -O -C panic=abort -C lto=fat -C strip=symbols modules/embers.rs -o screensaver.wasm

#![no_std]

use core::ptr::addr_of_mut;

const MAX_PIXELS: usize = 1280 * 720;
const MAX_TEXT: usize = 8192;
const MAX_HEAT: usize = 255;

/// The theme's colors, in the order the host writes them.
#[repr(C)]
struct Colors {
    background: u32,
    foreground: u32,
    accent: u32,
    muted: u32,
    red: u32,
    yellow: u32,
    green: u32,
    cyan: u32,
    blue: u32,
    magenta: u32,
    orange: u32,
    brown: u32,
}

struct Embers {
    width: usize,
    height: usize,
    random: u32,
    colors: Colors,
    text: [u8; MAX_TEXT],
    text_length: usize,
    ramp: [u32; MAX_HEAT + 1],
    fuel: [bool; MAX_PIXELS],
    heat: [u8; MAX_PIXELS],
    pixels: [u32; MAX_PIXELS],
}

static mut EMBERS: Embers = Embers {
    width: 0,
    height: 0,
    random: 0,
    colors: Colors {
        background: 0,
        foreground: 0,
        accent: 0,
        muted: 0,
        red: 0,
        yellow: 0,
        green: 0,
        cyan: 0,
        blue: 0,
        magenta: 0,
        orange: 0,
        brown: 0,
    },
    text: [0; MAX_TEXT],
    text_length: 0,
    ramp: [0; MAX_HEAT + 1],
    fuel: [false; MAX_PIXELS],
    heat: [0; MAX_PIXELS],
    pixels: [0; MAX_PIXELS],
};

/// A module is only ever called from one thread, one call at a time.
fn embers() -> &'static mut Embers {
    unsafe { &mut *addr_of_mut!(EMBERS) }
}

/// Pixels along the display's shorter side. The host works out the other one.
#[unsafe(no_mangle)]
pub extern "C" fn size() -> i32 {
    270
}

#[unsafe(no_mangle)]
pub extern "C" fn fps() -> i32 {
    30
}

#[unsafe(no_mangle)]
pub extern "C" fn colors() -> *mut u32 {
    (&raw mut embers().colors).cast()
}

#[unsafe(no_mangle)]
pub extern "C" fn branding(length: i32) -> *mut u8 {
    let embers = embers();
    if length as usize > MAX_TEXT {
        return core::ptr::null_mut();
    }
    embers.text_length = length as usize;
    embers.text.as_mut_ptr()
}

#[unsafe(no_mangle)]
pub extern "C" fn init(width: i32, height: i32, seed: i32) {
    let embers = embers();
    embers.width = width as usize;
    embers.height = height as usize;
    embers.random = seed as u32 | 1;

    let stops = [
        embers.colors.background,
        embers.colors.red,
        embers.colors.orange,
        embers.colors.yellow,
        embers.colors.foreground,
    ];
    for heat in 0..=MAX_HEAT {
        let place = heat * (stops.len() - 1);
        let stop = (place / MAX_HEAT).min(stops.len() - 2);
        embers.ramp[heat] = mix(stops[stop], stops[stop + 1], place - stop * MAX_HEAT);
    }

    embers.lay_fuel();
    // Burning from the first frame shown, not catching fire in front of you.
    for _ in 0..120 {
        embers.burn();
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn frame(_milliseconds: i32) -> *const u32 {
    let embers = embers();
    embers.burn();
    let count = embers.width * embers.height;
    for (pixel, heat) in embers.pixels[..count].iter_mut().zip(&embers.heat[..count]) {
        *pixel = embers.ramp[*heat as usize];
    }
    embers.pixels.as_ptr()
}

impl Embers {
    fn random(&mut self) -> u32 {
        self.random ^= self.random << 13;
        self.random ^= self.random >> 17;
        self.random ^= self.random << 5;
        self.random
    }

    fn burn(&mut self) {
        let (width, count) = (self.width, self.width * self.height);
        let mut dice = 0;
        for at in 0..count {
            if at % 8 == 0 {
                dice = self.random();
            }
            let roll = (dice & 15) as usize;
            dice >>= 4;
            self.heat[at] = if self.fuel[at] {
                // Hot enough to read as letters, uneven enough to flicker.
                (175 + roll * 5) as u8
            } else if at + width + 1 < count {
                // Mostly straight up, now and then a pixel to either side.
                let from = at + width + [0, 1, 1, 2][roll & 3] - 1;
                self.heat[from].saturating_sub([0, 3, 6, 9][roll >> 2])
            } else {
                0
            };
        }
    }

    /// Marks the pixels that burn: the text, one block to a character, a
    /// little below the middle so the flames have room.
    fn lay_fuel(&mut self) {
        let text = core::str::from_utf8(&self.text[..self.text_length]).unwrap_or("");
        let rows = text.lines().count().max(1);
        let columns = text.lines().map(|line| line.chars().count()).max().unwrap_or(1).max(1);
        let cell = (self.width * 4 / 5 / columns).min(self.height / 2 / (rows * 2)).max(1);
        let left = self.width.saturating_sub(columns * cell) / 2;
        let top = (self.height * 3 / 5).saturating_sub(rows * cell);

        for (row, line) in text.lines().enumerate() {
            for (column, letter) in line.chars().enumerate() {
                let (from, to) = match letter {
                    letter if letter.is_whitespace() => continue,
                    '▀' => (0, cell),
                    '▄' => (cell, cell * 2),
                    _ => (0, cell * 2),
                };
                for y in top + row * cell * 2 + from..top + row * cell * 2 + to {
                    for x in left + column * cell..left + (column + 1) * cell {
                        if x < self.width && y < self.height {
                            self.fuel[y * self.width + x] = true;
                        }
                    }
                }
            }
        }
    }
}

fn mix(from: u32, to: u32, amount: usize) -> u32 {
    let channel = |shift: u32| {
        let (from, to) = ((from >> shift & 255) as usize, (to >> shift & 255) as usize);
        (((from * (MAX_HEAT - amount) + to * amount) / MAX_HEAT) as u32) << shift
    };
    channel(16) | channel(8) | channel(0)
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    core::arch::wasm32::unreachable()
}
