use std::collections::VecDeque;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use clap::Parser;
use itertools::Itertools;
use log::*;

use snow_core::devices::{
    DeviceConfig, DeviceModel, DisplayConfig, FunctionConfig, built_in, bus_id,
};
use snow_core::emulator::comm::{EmulatorCommand, EmulatorEvent, EmulatorSpeed};
use snow_core::emulator::{Emulator, MachineConfig};
use snow_core::mac::MacModel;
use snow_core::tickable::{Tickable, Ticks};

#[derive(Parser)]
struct Args {
    rom: String,
    floppy: Option<String>,
    cycles: Ticks,
    fn_prefix: String,
    control_frame: String,
    out_dir: String,

    #[arg(long)]
    model: Option<MacModel>,

    #[arg(long)]
    display_rom: Option<String>,
}

fn deduplicate_with_counts<T: Clone + Eq>(arr: &[T]) -> Vec<(T, usize)> {
    arr.iter()
        .chunk_by(|&x| x.clone())
        .into_iter()
        .map(|(key, group)| (key, group.count()))
        .collect()
}

fn main() -> Result<()> {
    let mut display_width = 0;
    let mut display_height = 0;

    env_logger::Builder::from_default_env()
        .filter_level(log::LevelFilter::Debug)
        .init();
    let args = Args::parse();

    // Initialize ROM
    let rom = fs::read(&args.rom)?;
    let model = args.model.unwrap_or_else(|| {
        MacModel::detect_from_rom(&rom).expect("Cannot detect model from ROM file")
    });

    // Initialize emulator
    // The ROM of the display is that of the video of an SE/30, or of an 8-24 card in the
    // first slot of a Macintosh II
    let mut devices = vec![];
    if let Some(display_rom) = args.display_rom.as_deref() {
        let buses = model.buses();
        let (bus, slot, device) = match buses.iter().find(|bus| bus.id == bus_id::NUBUS) {
            Some(nubus) => (
                bus_id::NUBUS,
                nubus.slots[0].id.as_str(),
                Some(DeviceModel::DisplayCard824),
            ),
            None => (bus_id::BUILT_IN, built_in::VIDEO, None),
        };
        devices.push(DeviceConfig {
            bus: bus.into(),
            slot: slot.into(),
            model: device,
            rom: Some(display_rom.into()),
            function: FunctionConfig::Display(DisplayConfig::default()),
        });
    }
    let (mut emulator, displays, refused) =
        Emulator::new(&MachineConfig::new(&rom, model), devices)?;
    if let Some(refused) = refused.first() {
        bail!(
            "{} #{}: {}",
            refused.config.bus,
            refused.config.slot,
            refused.reason
        );
    }
    let frame_recv = displays.into_iter().next().context("No display")?.receiver;
    let cmd = emulator.create_cmd_sender();
    let event_recv = emulator.create_event_recv();
    if let Some(floppy_fn) = args.floppy {
        // Model-specific replay file
        let mut model_replay_fn = PathBuf::from_str(&floppy_fn)?;
        model_replay_fn.set_file_name(&args.fn_prefix);
        model_replay_fn.set_extension("snowr");
        // Generic replay file
        let mut replay_fn = PathBuf::from_str(&floppy_fn)?;
        replay_fn.set_extension("snowr");

        // Secondary floppy disk
        let mut secondary_fn = PathBuf::from_str(&floppy_fn)?;
        secondary_fn.set_extension(format!(
            "{}_2",
            secondary_fn.extension().unwrap().to_string_lossy()
        ));

        // The first two floppy drives of the Mac model, by the ids of their slots
        let buses = model.buses();
        let mut drives = buses
            .iter()
            .filter(|bus| bus.id == bus_id::SWIM)
            .flat_map(|bus| bus.slots.iter().map(|slot| slot.id.clone()));
        let mut insert = |image: PathBuf| -> Result<()> {
            let Some(slot) = drives.next() else {
                bail!("No floppy drive for '{}'", image.display());
            };
            cmd.send(EmulatorCommand::LoadMedia(
                bus_id::SWIM.to_string(),
                slot,
                image,
                false,
            ))?;
            Ok(())
        };
        insert(PathBuf::from(&floppy_fn))?;
        if secondary_fn.exists() {
            insert(secondary_fn)?;
        }

        // See if there's a replay file
        let try_replay = |replay_fn: &Path| -> Result<bool> {
            if replay_fn.exists() {
                let recording = serde_json::from_reader(fs::File::open(replay_fn)?)?;
                cmd.send(EmulatorCommand::ReplayInputRecording(recording, false))?;
                info!("Loaded recording file '{}'", replay_fn.display());
                Ok(true)
            } else {
                Ok(false)
            }
        };

        #[allow(clippy::if_same_then_else)]
        if try_replay(&model_replay_fn)? {
        } else if try_replay(&replay_fn)? {
        } else {
            info!("No replay file found");
        }
    }
    cmd.send(EmulatorCommand::Run)?;
    cmd.send(EmulatorCommand::SetSpeed(EmulatorSpeed::Uncapped))?;

    // Load control frame
    let control_frame = fs::read(&args.control_frame).ok();
    if control_frame.is_none() {
        warn!(
            "Could not load control frame: {}",
            PathBuf::from_str(&args.control_frame)?
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
        );
    }

    let mut fullgifencoder = None;

    let mut frames = VecDeque::<Vec<u8>>::new();
    let mut last_delay = 0;
    let mut control_seen = false;
    info!("Starting");
    let start = Instant::now();
    while emulator.get_cycles() < args.cycles {
        while let Some(buf) = {
            let mut lock = frame_recv.lock().unwrap();
            lock.pop_front()
        } {
            assert!(display_height == 0 || display_height == buf.height());
            assert!(display_width == 0 || display_width == buf.width());
            display_height = buf.height();
            display_width = buf.width();

            if fullgifencoder.is_none() {
                fullgifencoder = Some(gif::Encoder::new(
                    File::create(format!("{}/{}-full.gif", args.out_dir, args.fn_prefix))?,
                    display_width,
                    display_height,
                    &[],
                )?);
                fullgifencoder
                    .as_mut()
                    .unwrap()
                    .set_repeat(gif::Repeat::Infinite)?;
            }

            let frame = buf.into_inner();

            if !frames.is_empty() && frame == *frames.back().unwrap() {
                last_delay += 1;
            } else {
                let mut fcopy = frame.clone();
                let mut gframe = gif::Frame::from_rgba(display_width, display_height, &mut fcopy);
                gframe.delay = last_delay;
                fullgifencoder.as_mut().unwrap().write_frame(&gframe)?;
                last_delay = 0;
            }

            if let Some(cf) = control_frame.as_ref() {
                control_seen |= *cf == frame;
            }
            while frames.len() >= 120 {
                frames.pop_front();
            }
            frames.push_back(frame);
        }
        while let Ok(event) = event_recv.try_recv() {
            match event {
                EmulatorEvent::Status(s) => {
                    info!("Event: Status: {:?}", s);
                    if !s.running && s.cycles > 100 {
                        bail!("Emulator stopped");
                    }
                }
                _ => info!("Event: {}", event),
            }
        }
        emulator.tick(1, ())?;
    }

    let duration = (Instant::now() - start).as_secs_f64();
    log::info!(
        "Completed {} cycles in {:0.04}s ({:0.04} cycles/sec)",
        args.cycles,
        duration,
        args.cycles as f64 / duration,
    );

    if !frames.is_empty() {
        // Finish full recording
        if last_delay > 0 {
            let mut fcopy = frames.back().unwrap().clone();
            let mut gframe = gif::Frame::from_rgba(display_width, display_height, &mut fcopy);
            gframe.delay = last_delay;
            fullgifencoder.as_mut().unwrap().write_frame(&gframe)?;
        }

        // Write still screenshot
        let frame = frames.back().unwrap();
        let mut encoder = png::Encoder::new(
            File::create(format!("{}/{}.png", args.out_dir, args.fn_prefix))?,
            display_width as u32,
            display_height as u32,
        );
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Best);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(frame)?;
        fs::write(format!("{}/{}.frame", args.out_dir, args.fn_prefix), frame)?;

        // Write animated short
        write_gif(
            format!("{}/{}.gif", args.out_dir, args.fn_prefix),
            display_width,
            display_height,
            &mut frames,
        )?;
    }

    if !control_seen {
        std::process::exit(2);
    }
    Ok(())
}

fn write_gif<P: AsRef<Path>>(
    file: P,
    width: u16,
    height: u16,
    frames: &mut VecDeque<Vec<u8>>,
) -> Result<(), anyhow::Error> {
    let gifout = File::create(file)?;
    let mut gifencoder = gif::Encoder::new(gifout, width, height, &[])?;
    gifencoder.set_repeat(gif::Repeat::Infinite)?;
    let mut dedup_frames = deduplicate_with_counts(frames.make_contiguous());
    for oframe in &mut dedup_frames {
        let mut gframe = gif::Frame::from_rgba(width, height, &mut oframe.0);
        gframe.delay = oframe.1 as u16;
        gifencoder.write_frame(&gframe)?;
    }
    info!(
        "deduplicated {} frames to {}",
        frames.len(),
        dedup_frames.len()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_dedup_empty_array() {
        let arr: Vec<i32> = vec![];
        let result = deduplicate_with_counts(&arr);
        assert_eq!(result, vec![]);
    }

    #[test]
    fn test_dedup_single_element() {
        let arr = vec![42];
        let result = deduplicate_with_counts(&arr);
        assert_eq!(result, vec![(42, 1)]);
    }

    #[test]
    fn test_dedup_consecutive_duplicates() {
        let arr = vec![1, 1, 1];
        let result = deduplicate_with_counts(&arr);
        assert_eq!(result, vec![(1, 3)]);
    }

    #[test]
    fn test_dedup_mixed_elements() {
        let arr = vec![1, 2, 3, 4];
        let result = deduplicate_with_counts(&arr);
        assert_eq!(result, vec![(1, 1), (2, 1), (3, 1), (4, 1)]);
    }

    #[test]
    fn test_dedup_realistic() {
        let arr = vec![1, 1, 1, 5, 6, 7, 7, 1];
        let result = deduplicate_with_counts(&arr);
        assert_eq!(result, vec![(1, 3), (5, 1), (6, 1), (7, 2), (1, 1)]);
    }

    #[test]
    fn test_dedup_different_data_types() {
        let arr = vec!["a", "a", "b", "c", "c"];
        let result = deduplicate_with_counts(&arr);
        assert_eq!(result, vec![("a", 2), ("b", 1), ("c", 2)]);
    }

    #[test]
    fn test_dedup_alternating_elements() {
        let arr = vec![1, 2, 1, 2, 1];
        let result = deduplicate_with_counts(&arr);
        assert_eq!(result, vec![(1, 1), (2, 1), (1, 1), (2, 1), (1, 1)]);
    }
}
