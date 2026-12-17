//! End-to-end recovery tests on real files: durable fragments, torn tails,
//! in-place recovery and remux.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

use qrecord_mux::journal;
use qrecord_mux::scan::{StopReason, recover_in_place, scan_file};
use qrecord_mux::writer::{AudioConfig, Sample, VideoConfig};
use qrecord_mux::{RecordingFile, remux_to_mp4};

fn tmp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("qrecord-it-{}-{}", name, std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn avcc() -> Vec<u8> {
    vec![
        0x01, 0x42, 0x00, 0x1F, 0xFF, 0xE1, 0x00, 0x04, 0x67, 0x42, 0x00, 0x1F, 0x01, 0x00, 0x02,
        0x68, 0xCE,
    ]
}

fn record(path: &PathBuf, journal_path: Option<&PathBuf>, fragments: u32) {
    let vcfg = VideoConfig::new(1280, 720, avcc());
    let acfg = AudioConfig::aac_lc(48_000, 2, vec![0x11, 0x90]);
    let mut rec =
        RecordingFile::create(path, &vcfg, Some(&acfg), journal_path.map(|p| p.as_path())).unwrap();
    for i in 0..fragments {
        let video = vec![
            Sample::new(
                vec![0x10 + i as u8; 300 + i as usize * 5],
                3000,
                i as u64 * 6000,
                true,
            ),
            Sample::new(
                vec![0x20 + i as u8; 120],
                3000,
                i as u64 * 6000 + 3000,
                false,
            ),
        ];
        let audio: Vec<Sample> = (0..3)
            .map(|j| {
                Sample::new(
                    vec![0x30 + i as u8; 48],
                    1024,
                    (i as u64 * 3 + j) * 1024,
                    false,
                )
            })
            .collect();
        rec.write_fragment(&video, &audio).unwrap();
    }
    // Simulate a kill: no finish(), just let the value drop.
    drop(rec);
}

#[test]
fn durable_recording_recovers_all_fragments_after_power_cut() {
    let dir = tmp_dir("powercut");
    let path = dir.join("rec.fmp4");
    let jpath = dir.join("rec.qjournal");
    record(&path, Some(&jpath), 6);

    // The journal has one fsynced record per fragment.
    let records = journal::read(&jpath).unwrap();
    assert_eq!(records.len(), 6);
    let last = records.last().unwrap();
    assert_eq!(last.end_offset, fs::metadata(&path).unwrap().len());

    // A "torn tail": 137 bytes of the next fragment were written before power died.
    {
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(&[0xDEu8; 137]).unwrap();
        f.sync_all().unwrap();
    }

    let rec = recover_in_place(&path).unwrap();
    assert_eq!(rec.truncated, 137);
    assert_eq!(rec.report.fragments.len(), 6);
    // Scanning stopped at the garbage tail; after truncation the file is clean again.
    assert_eq!(rec.report.stop, StopReason::InvalidBox);
    assert_eq!(fs::metadata(&path).unwrap().len(), last.end_offset);
    let after = scan_file(&path).unwrap();
    assert_eq!(after.stop, StopReason::CleanEndOfFile);
    assert!(after.is_clean());
    assert!((rec.report.duration_secs() - 6.0 * 2.0 / 30.0).abs() < 1e-9);

    let mp4 = dir.join("rec.mp4");
    let res = remux_to_mp4(&path, &mp4).unwrap();
    assert!((res.video_duration_secs - 0.4).abs() < 1e-9);
    assert_eq!(res.samples, 6 * (2 + 3));
    assert_eq!(res.bytes_written, fs::metadata(&mp4).unwrap().len());
    fs::remove_dir_all(&dir).ok();
}

#[test]
fn partial_fragment_at_every_interesting_cut_recovers_previous_fragments() {
    let dir = tmp_dir("cuts");
    let clean = dir.join("clean.fmp4");
    record(&clean, None, 4);
    let full = fs::read(&clean).unwrap();
    let report = scan_file(&clean).unwrap();
    assert_eq!(report.fragments.len(), 4);

    let mut cuts: Vec<usize> = Vec::new();
    for f in &report.fragments {
        let start = f.moof_offset as usize;
        let end = f.end_offset as usize;
        // cut inside the moof header, inside the moof body, at the mdat header, inside the mdat payload, one byte before the end
        for c in [
            start + 1,
            start + 12,
            start + 40,
            (start + end) / 2,
            end - 1,
        ] {
            if c > 0 && c < full.len() {
                cuts.push(c);
            }
        }
    }
    for (n, cut) in cuts.iter().enumerate() {
        let p = dir.join(format!("cut-{n}.fmp4"));
        fs::write(&p, &full[..*cut]).unwrap();
        let rec = recover_in_place(&p).unwrap();
        let expected = report
            .fragments
            .iter()
            .filter(|f| f.end_offset <= *cut as u64)
            .count();
        assert_eq!(rec.report.fragments.len(), expected, "cut={cut}");
        // A recovered file always remuxes (when at least one fragment survived).
        if expected > 0 {
            let mp4 = dir.join(format!("cut-{n}.mp4"));
            let res = remux_to_mp4(&p, &mp4);
            assert!(res.is_ok(), "cut={cut}: remux failed: {:?}", res.err());
        }
        assert_eq!(fs::metadata(&p).unwrap().len(), rec.report.last_good_end);
    }
    fs::remove_dir_all(&dir).ok();
}

#[test]
fn zero_preallocated_tail_is_dropped_on_recovery() {
    let dir = tmp_dir("zero");
    let path = dir.join("rec.fmp4");
    record(&path, None, 3);
    let clean_len = fs::metadata(&path).unwrap().len();
    {
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(&vec![0u8; 64 * 1024]).unwrap();
        f.sync_all().unwrap();
    }
    let rec = recover_in_place(&path).unwrap();
    assert_eq!(rec.report.fragments.len(), 3);
    assert_eq!(rec.truncated, 64 * 1024);
    assert_eq!(fs::metadata(&path).unwrap().len(), clean_len);
    fs::remove_dir_all(&dir).ok();
}

#[test]
fn recovering_a_clean_file_changes_nothing() {
    let dir = tmp_dir("clean");
    let path = dir.join("rec.fmp4");
    record(&path, None, 2);
    let before = fs::read(&path).unwrap();
    let rec = recover_in_place(&path).unwrap();
    assert_eq!(rec.truncated, 0);
    assert_eq!(rec.report.stop, StopReason::CleanEndOfFile);
    assert_eq!(fs::read(&path).unwrap(), before);
    fs::remove_dir_all(&dir).ok();
}
