use std::{
    env,
    path::Path,
    process::ExitCode,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use omarchy_launch_screensaver::{
    engine::Animation, launch, module::Module, options, options::Options, show,
    wayland,
};

fn main() -> ExitCode {
    let parsed = match options::parse() {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("omarchy-launch-screensaver: {error}");
            return ExitCode::from(2);
        }
    };
    let Some(options) = parsed else {
        options::print_help();
        return ExitCode::SUCCESS;
    };
    let input = match options::load_input(&options) {
        Ok(input) => input,
        Err(error) => {
            eprintln!("omarchy-launch-screensaver: {error:#}");
            return ExitCode::FAILURE;
        }
    };
    if let Some(directory) = &options.look {
        return report(look(&options, directory, &input));
    }
    if options.headless {
        return report(run_headless(options, input));
    }
    report(run_overlay(options, input))
}

fn report(result: Result<i32>) -> ExitCode {
    match result {
        Ok(code) => ExitCode::from(code.clamp(0, 255) as u8),
        Err(error) => {
            eprintln!("omarchy-launch-screensaver: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn look(options: &Options, directory: &Path, input: &str) -> Result<i32> {
    let module = load_module(options, input)?.context("--look needs a --module")?;
    show::look(&module, directory, options.seconds, seed(options))?;
    Ok(0)
}

fn load_module(options: &Options, input: &str) -> Result<Option<Module>> {
    let Some(path) = &options.module else {
        return Ok(None);
    };
    Ok(Some(Module::load(path, &options.colors, input)?))
}

fn seed(options: &Options) -> i32 {
    options.seed.unwrap_or_else(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(1, |time| u64::from(time.subsec_nanos()) ^ time.as_secs())
    }) as i32
}

fn run_overlay(options: Options, input: String) -> Result<i32> {
    if launch::already_running() {
        return Ok(0);
    }
    let Some(_instance_lock) = launch::acquire_lock() else {
        return Ok(0);
    };
    if launch::toggled_off() && !options.force {
        return Ok(1);
    }
    if launch::session_locked() && !options.force {
        return Ok(0);
    }
    if env::var_os("WAYLAND_DISPLAY").is_none() && env::var_os("WAYLAND_SOCKET").is_none() {
        anyhow::bail!("no WAYLAND_DISPLAY (use --headless on this box)");
    }
    // Before the cursor is hidden, so a module that will not load changes nothing.
    let module = load_module(&options, &input)?;
    let seed = seed(&options);
    launch::quiet_walker();
    let terminated = wayland::termination_flag()?;
    let _cursor = launch::CursorGuard::hide();
    wayland::run(input, options, module.map(|module| (module, seed)), terminated)
        .context("screensaver failed")?;
    Ok(0)
}

fn run_headless(options: Options, input: String) -> Result<i32> {
    let cols = if options.cols > 0 { options.cols } else { 80 };
    let rows = if options.rows > 0 { options.rows } else { 24 };
    let frame_count = options.frames;
    let mut animation = Animation::new(input, options, cols, rows)?;
    let mut frames = 0;
    while frames < frame_count {
        animation.advance()?;
        frames += 1;
    }
    let mut non_space = 0usize;
    let mut empty_rows = 0usize;
    for row in animation.cells().chunks(animation.cols() as usize) {
        let occupied = row
            .iter()
            .filter(|cell| cell.ch != ' ' && cell.ch != '\0')
            .count();
        non_space += occupied;
        empty_rows += usize::from(occupied == 0);
    }
    println!(
        "frames={frames} cells={}x{} non_space={non_space} empty_rows={empty_rows} effect={} backend=rust",
        animation.cols(),
        animation.rows(),
        animation.effect_name(),
    );
    if env::var_os("SSAVER_DUMP").is_some() {
        for row in animation.cells().chunks(animation.cols() as usize) {
            for cell in row {
                print!("{}", if cell.ch.is_control() { ' ' } else { cell.ch });
            }
            println!();
        }
    }
    Ok(0)
}
