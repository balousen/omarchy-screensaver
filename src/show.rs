//! Runs a module beside the Wayland thread, and to be looked at without one.

use std::{
    fs,
    path::Path,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use smithay_client_toolkit::reexports::calloop::channel;

use crate::module::{self, Module};

/// How long a module may take from being started to its first picture.
pub const LOAD_LIMIT: Duration = Duration::from_secs(5);
/// A module that computes for a while rests four times as long, which holds all
/// its displays together to a fifth of one core.
const REST: u32 = 4;

pub struct Picture {
    pub pixels: Vec<u32>,
    pub size: (i32, i32),
    pub period: Duration,
    pub spent: Duration,
}

pub struct Reply {
    pub worker: u64,
    pub picture: Result<Picture>,
}

/// A thread that owns one instance of the module. It is asked for a picture at
/// a time and never waited for, so whatever the module does, the thread that
/// hears the keyboard goes on hearing it. Dropping this ends the thread at its
/// next picture.
pub struct Worker {
    pub id: u64,
    pub display: (i32, i32),
    pub started: Instant,
    pub due: Instant,
    pub waiting: bool,
    pub shown: Option<Vec<u32>>,
    requests: mpsc::Sender<i32>,
}

impl Worker {
    pub fn start(
        module: Module,
        id: u64,
        display: (i32, i32),
        seed: i32,
        replies: channel::Sender<Reply>,
    ) -> Self {
        let (requests, asked) = mpsc::channel();
        thread::spawn(move || {
            let mut player = match module.start(display, seed) {
                Ok(player) => player,
                Err(error) => {
                    let picture = Err(error.into());
                    let _ = replies.send(Reply {
                        worker: id,
                        picture,
                    });
                    return;
                }
            };
            for milliseconds in asked {
                let began = Instant::now();
                let picture = player
                    .frame(milliseconds)
                    .map(|pixels| Picture {
                        pixels,
                        size: (player.width, player.height),
                        period: Duration::from_secs(1) / player.fps as u32,
                        spent: began.elapsed(),
                    })
                    .map_err(Into::into);
                let failed = picture.is_err();
                if replies
                    .send(Reply {
                        worker: id,
                        picture,
                    })
                    .is_err()
                    || failed
                {
                    return;
                }
            }
        });
        let now = Instant::now();
        Self {
            id,
            display,
            started: now,
            due: now,
            waiting: false,
            shown: None,
            requests,
        }
    }

    pub fn ask(&mut self) {
        let _ = self
            .requests
            .send(self.started.elapsed().as_millis() as i32);
        self.waiting = true;
    }

    pub fn schedule(&mut self, period: Duration, spent: Duration, displays: u32) {
        self.due = next_due(self.due, Instant::now(), period, spent, displays);
    }
}

/// On the beat when it keeps up, and otherwise once it has rested.
fn next_due(
    due: Instant,
    now: Instant,
    period: Duration,
    spent: Duration,
    displays: u32,
) -> Instant {
    let rest = spent * ((REST + 1) * displays.max(1) - 1);
    (due + period).max(now + rest)
}

/// Runs a module at its own pace without a display, for `omarchy agent look
/// screensaver`: an early and a late picture, and the CPU used between them for
/// the module and for enlarging what it draws.
pub fn look(module: &Module, directory: &Path, seconds: u64, seed: i32) -> Result<()> {
    let display = (1920, 1080);
    let mut player = module.start(display, seed)?;
    let size = (player.width, player.height);
    let times = module::enlargement(display, size);
    let mut buffer = vec![0; (size.0 * size.1 * times * times * 4) as usize];
    let period = Duration::from_secs(1) / player.fps as u32;

    let began = Instant::now();
    let mut due = began;
    let mut measured = None;
    let mut frames = 0;
    loop {
        let start = Instant::now();
        let elapsed = start - began;
        let picture = player.frame(elapsed.as_millis() as i32)?;
        let spent = start.elapsed();
        module::enlarge(&picture, size.0, times, &mut buffer);
        frames += 1;
        if measured.is_none() && elapsed >= Duration::from_secs(1) {
            write_picture(&directory.join("early.ppm"), &buffer, size, times)?;
            measured = Some((cpu_ticks()?, Instant::now()));
            frames = 0;
        }
        if elapsed >= Duration::from_secs(seconds) {
            break;
        }
        due = next_due(due, Instant::now(), period, spent, 1);
        thread::sleep(due.saturating_duration_since(Instant::now()));
    }

    let (ticks, since) = measured.context("looked for too short a time")?;
    let wall = since.elapsed().as_secs_f64();
    // The kernel reports CPU time to programs in hundredths of a second.
    let share = (cpu_ticks()? - ticks) as f64 / wall;
    write_picture(&directory.join("late.ppm"), &buffer, size, times)?;
    fs::write(directory.join("cpu"), format!("{}\n", share.round() as u64))?;
    eprintln!("SCREENSAVER_FPS {}", (f64::from(frames) / wall).round());
    eprintln!("SCREENSAVER_SIZE {}x{}", size.0, size.1);
    eprintln!("SCREENSAVER_CPU {share:.1}");
    Ok(())
}

fn cpu_ticks() -> Result<u64> {
    let stat = fs::read_to_string("/proc/self/stat")?;
    let fields = stat.rsplit_once(')').context("reading /proc/self/stat")?.1;
    let mut fields = fields.split_whitespace().skip(11);
    let mut next = || -> Result<u64> { Ok(fields.next().context("reading CPU time")?.parse()?) };
    Ok(next()? + next()?)
}

fn write_picture(path: &Path, buffer: &[u8], size: (i32, i32), times: i32) -> Result<()> {
    let mut file = format!("P6 {} {} 255\n", size.0 * times, size.1 * times).into_bytes();
    for pixel in buffer.as_chunks::<4>().0 {
        file.extend([pixel[2], pixel[1], pixel[0]]);
    }
    fs::write(path, file).with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn module(frame: &str) -> Module {
        let wat = format!(
            r#"(module (memory (export "memory") 8)
                 (func (export "init") (param i32 i32 i32))
                 (func (export "frame") (param i32) (result i32) {frame}))"#
        );
        Module::compile(&wat::parse_str(wat).unwrap(), "", "").unwrap()
    }

    #[test]
    fn asking_never_waits_for_a_module_that_hangs() {
        let (replies, answers) = channel::channel();
        let module = module("(loop (br 0)) (i32.const 0)");
        let began = Instant::now();
        let mut worker = Worker::start(module, 7, (320, 180), 1, replies);
        worker.ask();
        assert!(began.elapsed() < Duration::from_millis(500));
        let reply = answers.recv().unwrap();
        assert_eq!(reply.worker, 7);
        assert!(reply.picture.is_err());
    }

    #[test]
    fn a_heavy_module_rests() {
        let now = Instant::now();
        let ms = Duration::from_millis;
        assert_eq!(next_due(now, now, ms(33), ms(1), 1), now + ms(33));
        assert_eq!(next_due(now, now, ms(33), ms(20), 1), now + ms(80));
        assert_eq!(next_due(now, now, ms(33), ms(20), 2), now + ms(180));
    }
}
