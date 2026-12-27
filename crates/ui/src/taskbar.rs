//! Makes the taskbar clear, or gives it the color of the wallpaper on its display.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use frame_desktop_host::taskbar::{TaskbarColor, Taskbars, taskbar_is_light};
use frame_scene::{AppSettings, TASKBAR_CLEAR, TASKBAR_WALLPAPER, normalize_wallpaper_key};
use image::RgbImage;

/// Explorer resets the taskbar now and then; this is how long that shows at most.
const REPAINT_AFTER: Duration = Duration::from_secs(1);

type Rgb = [u8; 3];

pub(crate) struct TaskbarPainter {
    bars: Taskbars,
    next: Instant,
    /// The color of each preview file, `None` while it is worked out or when it has none.
    colors: HashMap<PathBuf, Option<Rgb>>,
    found_tx: Sender<(PathBuf, Option<Rgb>)>,
    found_rx: Receiver<(PathBuf, Option<Rgb>)>,
}

impl TaskbarPainter {
    pub(crate) fn new(worker_exe: &Path) -> Self {
        let copy_dir = std::env::var_os("LOCALAPPDATA")
            .map_or_else(std::env::temp_dir, PathBuf::from)
            .join("frame-rust")
            .join("taskbar");
        let (found_tx, found_rx) = mpsc::channel();
        Self {
            // It is installed beside the worker.
            bars: Taskbars::new(worker_exe.with_file_name("frame_taskbar_tap.dll"), copy_dir),
            next: Instant::now(),
            colors: HashMap::new(),
            found_tx,
            found_rx,
        }
    }

    /// Shows changed settings at the next [`Self::tick`].
    pub(crate) fn refresh(&mut self) {
        self.next = Instant::now();
    }

    /// Call regularly. `preview_of` gives the thumbnail key and the preview file of the wallpaper
    /// with that normalized path.
    pub(crate) fn tick(
        &mut self,
        settings: &AppSettings,
        preview_of: impl Fn(&str) -> Option<(String, PathBuf)>,
    ) {
        while let Ok((preview, color)) = self.found_rx.try_recv() {
            self.colors.insert(preview, color);
            self.refresh();
        }
        if Instant::now() < self.next {
            return;
        }
        self.next = Instant::now() + REPAINT_AFTER;
        match settings.taskbar_style.as_str() {
            TASKBAR_CLEAR => self.bars.paint(|_| TaskbarColor {
                rgb: [0; 3],
                alpha: 0,
            }),
            TASKBAR_WALLPAPER => {
                let light = taskbar_is_light();
                let alpha = (u32::from(settings.taskbar_opacity) * 255 / 100) as u8;
                let (colors, found_tx) = (&mut self.colors, &self.found_tx);
                let colors = std::cell::RefCell::new(colors);
                self.bars.paint(|display| {
                    let color = (!settings.wallpapers_stopped)
                        .then(|| settings.assignment_for_monitor(display))
                        .flatten()
                        .and_then(|a| preview_of(&normalize_wallpaper_key(&a.wallpaper_path)))
                        .and_then(|(key, preview)| {
                            *colors
                                .borrow_mut()
                                .entry(preview)
                                .or_insert_with_key(|preview| {
                                    find_color(key, preview.clone(), found_tx.clone());
                                    None
                                })
                        });
                    TaskbarColor {
                        rgb: readable(color.unwrap_or([128; 3]), light),
                        alpha,
                    }
                });
            }
            _ => self.bars.restore(),
        }
    }

    /// Gives the taskbar back to Windows.
    pub(crate) fn restore(&mut self) {
        self.bars.restore();
    }
}

/// Works the color of a preview out on another thread: a video preview takes a while.
fn find_color(key: String, preview: PathBuf, found: Sender<(PathBuf, Option<Rgb>)>) {
    let spawned = thread::Builder::new()
        .name("frame-taskbar-color".into())
        .spawn(move || {
            let color = crate::protocol::load_or_build_thumbnail(&key, &preview)
                .and_then(|jpeg| image::load_from_memory(&jpeg).ok())
                .and_then(|picture| main_color(&picture.thumbnail(64, 64).to_rgb8()));
            let _ = found.send((preview, color));
        });
    if let Err(err) = spawned {
        tracing::warn!("no thread for the taskbar color: {err}");
    }
}

/// The color that stands out most: common colors win, and vivid ones count more than gray.
fn main_color(picture: &RgbImage) -> Option<Rgb> {
    // Sums of the colors that share their upper three bits per channel, and their weight.
    let mut groups: HashMap<Rgb, ([f32; 3], f32)> = HashMap::new();
    for pixel in picture.pixels() {
        let (max, min) = (pixel.0.iter().max()?, pixel.0.iter().min()?);
        let vividness = f32::from(max - min) / 255.0;
        let weight = 0.1 + vividness;
        let (sum, total) = groups.entry(pixel.0.map(|c| c >> 5)).or_default();
        for (sum, channel) in sum.iter_mut().zip(pixel.0) {
            *sum += f32::from(channel) * weight;
        }
        *total += weight;
    }
    let (sum, total) = groups.into_values().max_by(|a, b| a.1.total_cmp(&b.1))?;
    Some(sum.map(|channel| (channel / total).round() as u8))
}

/// Makes a color dark enough for the white text of the dark theme, or light enough for the black
/// text of the light one, and keeps its hue.
fn readable(rgb: Rgb, light: bool) -> Rgb {
    let brightness = |[r, g, b]: [f32; 3]| 0.299 * r + 0.587 * g + 0.114 * b;
    let color = rgb.map(f32::from);
    let now = brightness(color);
    let changed = if light {
        let wanted = 185.0;
        let mix = ((wanted - now) / (255.0 - now).max(1.0)).clamp(0.0, 1.0);
        color.map(|c| c + (255.0 - c) * mix)
    } else {
        let wanted = 80.0;
        color.map(|c| c * (wanted / now.max(1.0)).min(1.0))
    };
    changed.map(|c| c.round() as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_main_color_is_common_and_vivid() {
        // Mostly gray, a third blue, and a speck of red.
        let picture = RgbImage::from_fn(30, 30, |x, y| {
            image::Rgb(match (x, y) {
                (0, 0) => [255, 0, 0],
                (0..10, _) => [20, 40, 200],
                _ => [90, 90, 90],
            })
        });
        assert_eq!(main_color(&picture), Some([20, 40, 200]));
        let gray = RgbImage::from_pixel(4, 4, image::Rgb([90, 90, 90]));
        assert_eq!(main_color(&gray), Some([90, 90, 90]));
        assert_eq!(main_color(&RgbImage::new(0, 0)), None);
    }

    #[test]
    fn text_stays_readable_on_any_color() {
        let brightness =
            |[r, g, b]: Rgb| 0.299 * f32::from(r) + 0.587 * f32::from(g) + 0.114 * f32::from(b);
        for color in [[0, 0, 0], [255, 255, 255], [255, 220, 0], [10, 20, 120]] {
            assert!(brightness(readable(color, false)) <= 81.0, "{color:?}");
            assert!(brightness(readable(color, true)) >= 184.0, "{color:?}");
        }
        // One that is fine already stays as it is.
        assert_eq!(readable([10, 20, 120], false), [10, 20, 120]);
        assert_eq!(readable([255, 255, 255], true), [255, 255, 255]);
    }
}
