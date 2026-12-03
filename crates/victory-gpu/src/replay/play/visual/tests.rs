use super::*;
use wire::{Barrier, Blob, Cmd, Content, Desc, List, Place, Present, Resource, Slot, Submit, Wire};

#[test]
fn threshold_uses_largest_channel_and_marks_spatially_distinct_probes() {
    let a = [0; 18];
    let b = [0, 0, 3, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0];
    let d = difference(&a, &b, (3, 2), 1);
    assert_eq!((d.changed, d.peak), (2, 3));
    assert_eq!(d.points, [(0, 0), (2, 1)]);
    assert_eq!(d.mask.iter().filter(|&&v| v != 0).count(), 2);
    assert_eq!(difference(&a, &b, (3, 2), 3).changed, 0);
    assert!(difference(&a, &a, (3, 2), 0).points.is_empty());
}

const W: u32 = 160;
const H: u32 = 90;
const PITCH: u32 = 768;

fn capture(folder: &Path) -> Result<()> {
    for name in ["contents.bin", "deltas.bin", "shaders.bin"] {
        File::create(folder.join(name))?;
    }
    let refs = folder.join("xbox");
    fs::create_dir(&refs)?;
    let mut frame = Frame {
        adapter: "synthetic".into(),
        vendor: 0,
        device: 0,
        notes: vec![],
        heaps: vec![],
        resources: vec![Resource {
            id: 1,
            place: Place::BackBuffer {},
            desc: Desc {
                dimension: 3,
                alignment: 0,
                width: W.into(),
                height: H,
                depth: 1,
                mips: 1,
                format: 28,
                samples: [1, 0],
                layout: 0,
                flags: 1,
            },
            made_in: 0,
            clear: None,
            state: vec![0],
            idle: false,
            late: false,
            name: "test output".into(),
        }],
        roots: vec![],
        codes: vec![],
        pipelines: vec![],
        signatures: vec![],
        descriptor_heaps: vec![],
        query_heaps: vec![],
        lists: vec![],
        submits: vec![],
        contents: vec![Content {
            res: 1,
            first: 0,
            count: 1,
            len: u64::from(PITCH * (H - 1) + W * 4),
            file: wire::ZERO,
        }],
        presents: vec![],
    };
    let mut data = Vec::new();
    for i in 0..2 {
        let start = 32 + 12 * i;
        let view = Slot {
            kind: wire::slot::RTV,
            res: 1,
            ..Slot::EMPTY
        };
        let barrier = |before, after| Cmd::Barriers {
            all: vec![Barrier::Transition {
                flags: 0,
                res: 1,
                sub: 0,
                before,
                after,
            }],
        };
        let mut cmds = Vec::new();
        for cmd in [
            barrier(0, 4),
            Cmd::ClearTarget {
                view,
                color: [0., 0., 0., 1.],
                rects: vec![],
            },
            Cmd::ClearTarget {
                view,
                color: [0., 1., 1., 1.],
                rects: vec![[start, 20, start + 50, 70]],
            },
            // Same-value writes must not take credit for the changed texels.
            Cmd::ClearTarget {
                view,
                color: [0., 1., 1., 1.],
                rects: vec![[start, 20, start + 50, 70]],
            },
            barrier(4, 0),
        ] {
            cmd.put(&mut cmds);
        }
        frame.lists.push(List {
            kind: 0,
            commands: Blob(cmds),
        });
        frame.submits.push(Submit {
            frame: i as u32,
            lists: vec![i as u32],
            deltas: vec![],
            views: vec![],
        });
        frame.presents.push(Present {
            submits: (i + 1) as u32,
            res: 1,
            width: W,
            height: H,
            format: 28,
            pitch: PITCH,
            file: data.len() as u64,
        });
        let mut rgb = Vec::new();
        for y in 0..H as i32 {
            for x in 0..W as i32 {
                let on = (start..start + 50).contains(&x) && (20..70).contains(&y);
                let actual = if on { [0, 255, 255] } else { [0, 0, 0] };
                data.extend_from_slice(&actual);
                data.push(255);
                let reference = if on && i == 1 && x < start + 10 {
                    [255, 255, 0]
                } else {
                    actual
                };
                rgb.extend_from_slice(&reference);
            }
            data.extend(std::iter::repeat_n(0, (PITCH - W * 4) as usize));
        }
        save_png(
            &refs.join(format!("frame-{}.png", i + 1)),
            (W, H),
            png::ColorType::Rgb,
            &rgb,
        )?;
    }
    fs::write(folder.join("present.bin"), data)?;
    frame.write(&folder.join("frame.bin"))?;
    Ok(())
}

#[test]
fn rejects_unpaired_or_misaligned_references_without_publishing() -> Result<()> {
    let dir = tempfile::tempdir()?;
    capture(dir.path())?;
    let out = dir.path().join("report");
    let refs = dir.path().join("xbox");
    assert!(compare(dir.path(), &refs.join("frame-1.png"), &out, 0, &[]).is_err());
    save_png(
        &refs.join("frame-2.png"),
        (1, 1),
        png::ColorType::Rgb,
        &[0; 3],
    )?;
    assert!(compare(dir.path(), &refs, &out, 0, &[]).is_err());
    assert!(!out.exists());
    fs::create_dir(&out)?;
    fs::write(out.join("keep"), "original")?;
    assert!(compare(dir.path(), &refs, &out, 0, &[]).is_err());
    assert_eq!(fs::read(out.join("keep"))?, b"original");
    Ok(())
}

#[test]
#[ignore = "replays two synthetic presents on a D3D12 device"]
fn traces_the_changed_texel_to_its_clear_in_the_second_present() -> Result<()> {
    let dir = tempfile::tempdir()?;
    capture(dir.path())?;
    let out = dir.path().join("report");
    compare(dir.path(), &dir.path().join("xbox"), &out, 0, &[])?;
    let html = fs::read_to_string(out.join("index.html"))?;
    assert!(html.contains("0 of 14400 pixels above threshold"));
    assert!(html.contains("500 of 14400 pixels above threshold"));
    assert!(html.contains("1:2 clear"), "{html}");
    let log = fs::read_to_string(out.join("frame-2/commands.txt"))?;
    assert!(
        log.contains("Instrumented replay matches the recorded RGB image"),
        "{log}"
    );
    assert!(
        log.contains("1:2 clear") && !log.contains("0:2 clear") && !log.contains("1:3 clear"),
        "{log}"
    );
    assert!(
        fs::read_to_string(out.join("frame-1/commands.txt"))?.contains("No pixels above threshold")
    );
    // The recorded output can diverge from the instrumented run. Keep the
    // Xbox comparison intact and label the origin of the command history.
    let present_file = dir.path().join("present.bin");
    let mut bytes = fs::read(&present_file)?;
    bytes[(PITCH * H) as usize] = 45;
    fs::write(&present_file, bytes)?;
    let changed = dir.path().join("changed");
    compare(dir.path(), &dir.path().join("xbox"), &changed, 0, &[(0, 0)])?;
    assert!(
        fs::read_to_string(changed.join("frame-2/commands.txt"))?
            .contains("Command history describes the replay only")
    );

    fs::remove_file(dir.path().join("shaders.bin"))?;
    let unavailable = dir.path().join("unavailable");
    compare(dir.path(), &dir.path().join("xbox"), &unavailable, 0, &[])?;
    assert!(unavailable.join("frame-2/difference.png").is_file());
    assert!(
        fs::read_to_string(unavailable.join("index.html"))?
            .contains("GPU command history unavailable")
    );
    Ok(())
}
