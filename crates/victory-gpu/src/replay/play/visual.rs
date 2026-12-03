//! Compare Xbox reference frames to the actual recorded Victory presents.
//! Replay is used only to attribute changes in selected output texels.

use super::{Frame, Options, Player, gpu, pixel::Pixels, read_at, wire};
use anyhow::{Context, Result, bail, ensure};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

type Point = (u32, u32);

#[cfg(test)]
mod tests;

fn references(path: &Path, count: usize) -> Result<Vec<PathBuf>> {
    ensure!(count > 0, "capture contains no presents");
    if path.is_file() {
        ensure!(
            count == 1,
            "this capture has {count} presents; supply a directory with one PNG per present"
        );
        return Ok(vec![path.to_owned()]);
    }
    let mut pngs = 0;
    for entry in
        fs::read_dir(path).with_context(|| format!("reference directory {}", path.display()))?
    {
        let entry = entry?;
        if entry
            .path()
            .extension()
            .is_some_and(|x| x.eq_ignore_ascii_case("png"))
        {
            pngs += 1;
        }
    }
    ensure!(
        pngs == count,
        "expected {count} reference PNGs, found {pngs}"
    );
    (1..=count)
        .map(|i| {
            let file = path.join(format!("frame-{i}.png"));
            ensure!(
                file.is_file(),
                "missing aligned reference {}",
                file.display()
            );
            Ok(file)
        })
        .collect()
}

fn xbox_rgb(path: &Path, size: Point) -> Result<Vec<u8>> {
    let mut decoder = png::Decoder::new(BufReader::new(File::open(path)?));
    decoder.set_transformations(png::Transformations::EXPAND);
    let mut reader = decoder.read_info()?;
    let info = reader.info();
    ensure!(
        (info.width, info.height) == size,
        "Xbox image is {}x{}, Victory present is {}x{}; align the images before comparing",
        info.width,
        info.height,
        size.0,
        size.1
    );
    ensure!(
        info.animation_control.is_none() && info.bit_depth == png::BitDepth::Eight,
        "export one 8-bit SDR PNG per present"
    );
    if let Some(c) = info.coding_independent_code_points {
        ensure!(
            c.color_primaries == 1
                && c.transfer_function == 13
                && c.matrix_coefficients == 0
                && c.is_video_full_range_image,
            "convert the reference to full-range sRGB before comparing"
        );
    }
    let mut bytes = vec![0; reader.output_buffer_size().context("PNG is too large")?];
    let frame = reader.next_frame(&mut bytes)?;
    reader.finish()?;
    let channels = frame.color_type.samples();
    if frame.color_type == png::ColorType::Rgb {
        return Ok(bytes);
    }
    let mut rgb = Vec::with_capacity(size.0 as usize * size.1 as usize * 3);
    for p in bytes[..frame.buffer_size()].chunks_exact(channels) {
        match frame.color_type {
            png::ColorType::Rgba if p[3] == 255 => rgb.extend_from_slice(&p[..3]),
            png::ColorType::Grayscale => rgb.extend([p[0]; 3]),
            png::ColorType::GrayscaleAlpha if p[1] == 255 => rgb.extend([p[0]; 3]),
            _ => bail!("export an opaque SDR reference image"),
        }
    }
    Ok(rgb)
}

fn recorded_rgb(file: &File, p: &wire::Present) -> Result<Vec<u8>> {
    ensure!(
        (1..=16384).contains(&p.width)
            && (1..=16384).contains(&p.height)
            && u64::from(p.width) * u64::from(p.height) <= 8192 * 4320,
        "invalid or oversized present"
    );
    // Formats the SDR presenter uses, with four bytes per pixel.
    ensure!(
        matches!(p.format, 24 | 28 | 29 | 87 | 88 | 91 | 93),
        "unsupported SDR present format {}",
        p.format
    );
    let row = u64::from(p.width) * 4;
    ensure!(
        u64::from(p.pitch) >= row && p.pitch <= 16384 * 4,
        "invalid present pitch"
    );
    // The D3D footprint can omit the padding after the last row.
    let len = u64::from(p.height - 1) * u64::from(p.pitch) + row;
    let end = p.file.checked_add(len).context("invalid present offset")?;
    ensure!(end <= file.metadata()?.len(), "truncated present.bin");
    let mut bytes = vec![0; len as usize];
    read_at(file, &mut bytes, p.file)?;
    gpu::rgb(p.width, p.height, p.pitch, p.format, &bytes).context("cannot read recorded RGB")
}

struct Difference {
    mask: Vec<u8>,
    changed: usize,
    peak: u8,
    points: Vec<Point>,
}

fn difference(xbox: &[u8], victory: &[u8], (w, h): Point, threshold: u8) -> Difference {
    let mut mask = Vec::with_capacity(xbox.len() / 3);
    let mut regions = [(0u8, (0, 0)); 6];
    let mut changed = 0;
    let mut peak = 0;
    for (i, (a, b)) in xbox
        .chunks_exact(3)
        .zip(victory.chunks_exact(3))
        .enumerate()
    {
        let delta = a[0]
            .abs_diff(b[0])
            .max(a[1].abs_diff(b[1]))
            .max(a[2].abs_diff(b[2]));
        peak = peak.max(delta);
        let visible = delta > threshold;
        // Keep even a one-code difference visible; the log carries its exact value.
        mask.push(if visible {
            64 + (u16::from(delta) * 191 / 255) as u8
        } else {
            0
        });
        if visible {
            changed += 1;
            let (x, y) = (i as u32 % w, i as u32 / w);
            let tile = ((y * 2 / h) * 3 + x * 3 / w) as usize;
            if delta > regions[tile].0 {
                regions[tile] = (delta, (x, y));
            }
        }
    }
    let points = regions
        .into_iter()
        .filter(|(d, _)| *d > 0)
        .map(|(_, p)| p)
        .collect();
    Difference {
        mask,
        changed,
        peak,
        points,
    }
}

fn save_png(path: &Path, size: Point, color: png::ColorType, bytes: &[u8]) -> Result<()> {
    let mut file = BufWriter::new(File::create(path)?);
    let mut encoder = png::Encoder::new(&mut file, size.0, size.1);
    encoder.set_color(color);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(bytes)?;
    writer.finish()?;
    file.flush()?;
    Ok(())
}

fn trace(
    folder: &Path,
    capture: &Frame,
    index: usize,
    points: &[Point],
    recorded: &[u8],
    log: &mut String,
    last: &mut BTreeMap<Point, String>,
) -> Result<&'static str> {
    let present = &capture.presents[index];
    let end = present.submits as usize;
    let start = if index == 0 {
        0
    } else {
        capture.presents[index - 1].submits as usize
    };
    if start == end {
        return Ok("No GPU submissions between these presents.");
    }
    // Replay the complete prefix to preserve history. Only probe lists in the selected present.
    let mut frame = capture.clone();
    frame.submits.truncate(end);
    frame.presents.truncate(index + 1);
    let first_list = frame.submits[..start]
        .iter()
        .flat_map(|s| &s.lists)
        .filter(|&&id| id != wire::MISSING)
        .count() as u32;
    let opts = Options {
        loops: 1,
        ..Options::default()
    };
    let mut player = Player::from_frame(folder.to_owned(), frame, &opts, Instant::now())?;
    for note in &player.notes {
        writeln!(log, "{note}")?;
    }
    let probes = Pixels {
        texels: points
            .iter()
            .map(|&(x, y)| (present.res, 0, x, y))
            .collect(),
        lists: Some((first_list, u32::MAX)),
        ..Pixels::default()
    };
    player.pixel_events(
        &opts,
        &probes,
        &mut |line| {
            log.push_str(&line);
            log.push('\n');
        },
        Some(&mut |point, command| {
            last.insert(point, command.to_owned());
        }),
    )?;
    let bytes = player
        .contents(present.res)?
        .context("presented texture missing from replay")?;
    let output = gpu::rgb(
        present.width,
        present.height,
        present.pitch,
        present.format,
        &bytes,
    )
    .context("cannot verify traced output")?;
    Ok(if output == recorded {
        "Instrumented replay matches the recorded RGB image."
    } else {
        "Instrumented replay differs from the recording. Command history describes the replay only."
    })
}

/// The reference file corresponds to a single present. For sequences the
/// reference directory contains frame-1.png through frame-N.png, in present order.
pub fn compare(
    capture: &Path,
    reference: &Path,
    out: &Path,
    threshold: u8,
    selected: &[Point],
) -> Result<()> {
    ensure!(
        !out.try_exists()?,
        "report already exists: {}",
        out.display()
    );
    let folder = super::find(capture)?;
    let frame = Frame::read(&folder.join("frame.bin"))?;
    let mut previous = 0;
    for p in &frame.presents {
        ensure!(
            p.submits >= previous && p.submits as usize <= frame.submits.len(),
            "invalid present boundary"
        );
        previous = p.submits;
    }
    let refs = references(reference, frame.presents.len())?;
    let present_file = File::open(folder.join("present.bin"))?;
    ensure!(
        selected.len() <= 16,
        "choose at most 16 pixel probes per run"
    );
    let parent = out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let staging = tempfile::Builder::new()
        .prefix(".victory-visual-")
        .tempdir_in(parent)?;
    let mut html = String::from(include_str!("visual/header.html"));
    writeln!(
        html,
        "<p>Absolute differences in 8-bit SDR RGB. The mask lights up when any channel differs by more than {threshold}. Coordinates start at the top left.</p>"
    )?;
    for (i, (p, reference)) in frame.presents.iter().zip(refs).enumerate() {
        let n = i + 1;
        let size = (p.width, p.height);
        let victory =
            recorded_rgb(&present_file, p).with_context(|| format!("Victory present {n}"))?;
        let xbox = xbox_rgb(&reference, size)
            .with_context(|| format!("present {n}, {}", reference.display()))?;
        let diff = difference(&xbox, &victory, size, threshold);
        let points = if selected.is_empty() {
            &diff.points
        } else {
            selected
        };
        let dir = staging.path().join(format!("frame-{n}"));
        fs::create_dir(&dir)?;
        let mut log = String::from(
            "Probes on the presented surface. Values are sampled before and after supported commands. Same-value writes leave no visible change.\n",
        );
        for &(x, y) in points {
            ensure!(
                x < p.width && y < p.height,
                "pixel {x},{y} outside present {n} ({}x{})",
                p.width,
                p.height
            );
            let offset = (y as usize * p.width as usize + x as usize) * 3;
            writeln!(
                log,
                "Pixel {x},{y}  Xbox {:?}  recorded Victory {:?}",
                &xbox[offset..offset + 3],
                &victory[offset..offset + 3]
            )?;
        }
        let mut last = BTreeMap::new();
        let mut no_command = "No observed change";
        let status = if points.is_empty() {
            "No pixels above threshold; no probes requested."
        } else {
            match trace(&folder, &frame, i, points, &victory, &mut log, &mut last) {
                Ok(status) => status,
                Err(error) => {
                    last.clear();
                    no_command = "Trace unavailable";
                    writeln!(log, "GPU trace failed: {error:#}")?;
                    "GPU command history unavailable. See the trace log."
                }
            }
        };
        writeln!(log, "{status}")?;
        fs::write(dir.join("commands.txt"), log)?;
        save_png(&dir.join("xbox.png"), size, png::ColorType::Rgb, &xbox)?;
        save_png(
            &dir.join("victory.png"),
            size,
            png::ColorType::Rgb,
            &victory,
        )?;
        save_png(
            &dir.join("difference.png"),
            size,
            png::ColorType::Grayscale,
            &diff.mask,
        )?;
        writeln!(
            html,
            "<section><h2>Present {n}</h2><p>{} of {} pixels above threshold. Peak channel difference {} of 255. {status}</p><div class=\"images\">",
            diff.changed,
            diff.mask.len(),
            diff.peak
        )?;
        for (file, label) in [
            ("xbox", "Xbox reference"),
            ("victory", "Recorded Victory"),
            ("difference", "Difference mask"),
        ] {
            writeln!(
                html,
                "<figure><figcaption><a href=\"frame-{n}/{file}.png\">{label}</a></figcaption><img loading=\"lazy\" src=\"frame-{n}/{file}.png\" alt=\"{label}, present {n}\"></figure>"
            )?;
        }
        html.push_str("</div><output aria-live=\"polite\">Select a pixel to inspect its coordinates.</output>");
        if !points.is_empty() {
            html.push_str("<table><tr><th>Pixel</th><th>Xbox RGB</th><th>Victory RGB</th><th>Last observed GPU command (list:command)</th></tr>");
            for &(x, y) in points {
                let at = (y as usize * p.width as usize + x as usize) * 3;
                let command = last.get(&(x, y)).map_or(no_command, String::as_str);
                let safe = command
                    .replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;");
                writeln!(
                    html,
                    "<tr data-point=\"{x},{y}\"><td>{x},{y}</td><td>{:?}</td><td>{:?}</td><td>{safe}</td></tr>",
                    &xbox[at..at + 3],
                    &victory[at..at + 3]
                )?;
            }
            html.push_str("</table>");
        }
        writeln!(
            html,
            "<p><a href=\"frame-{n}/commands.txt\">GPU commands and probe values</a></p></section>"
        )?;
    }
    html.push_str("</body></html>\n");
    fs::write(staging.path().join("index.html"), html)?;
    // Publish only a complete report. Windows refuses to replace an existing directory.
    fs::rename(staging.path(), out).with_context(|| format!("publishing {}", out.display()))?;
    Ok(())
}
