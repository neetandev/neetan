//! Media isolation, mount lifecycle, reset and restore semantics, media saves
//! and moves, and filesystem confinement.
//!
//! Writable fixtures are mounted with a RAM backing, so the on-disk baseline
//! must stay byte-identical on every termination path. Byte-level retention of
//! guest writes in RAM is proven by the `device` crate unit tests; the HLE
//! machine here cannot be driven to write a disk within a bounded test, so these
//! tests cover the session orchestration: isolation, the mount lifecycle, the
//! retain-versus-discard distinction between hard reset and restore-startup, and
//! the path-escape rejections.

#[path = "common/harness.rs"]
mod harness;

use std::{sync::mpsc, time::Duration};

use automation::{
    CommonConfig, MessageProtocol, RunTermination, execute_script, watchdog::CancelHandle,
};
use common::temporary::TemporaryFolder;
use device::floppy::{
    FddType, FloppyContainer, blank_floppy_image_bytes, compression::Compression,
};
use harness::assert_completed_ok;

/// Builds a minimal one-track, one-sector D88 floppy image.
fn minimal_d88(payload_byte: u8) -> Vec<u8> {
    const HEADER_SIZE: usize = 0x2B0;
    const SECTOR_HEADER_SIZE: usize = 16;
    let mut image = vec![0u8; HEADER_SIZE];
    image[0x1B] = 0x10; // 2DD
    let track_offset = HEADER_SIZE as u32;
    image[0x20..0x24].copy_from_slice(&track_offset.to_le_bytes());

    let mut sector = vec![0u8; SECTOR_HEADER_SIZE];
    sector[0] = 0; // C
    sector[1] = 0; // H
    sector[2] = 1; // R
    sector[3] = 1; // N (256 bytes)
    sector[4..6].copy_from_slice(&1u16.to_le_bytes());
    sector[0x0E..0x10].copy_from_slice(&256u16.to_le_bytes());
    sector.extend(std::iter::repeat_n(payload_byte, 256));
    image.extend_from_slice(&sector);

    let total = image.len() as u32;
    image[0x1C..0x20].copy_from_slice(&total.to_le_bytes());
    image
}

/// A temporary workspace holding a script and its fixtures under one root.
struct Workspace {
    dir: TemporaryFolder,
}

impl Workspace {
    fn new(tag: &str) -> Self {
        Self {
            dir: TemporaryFolder::new(&format!("auto_media_{tag}")),
        }
    }

    fn write(&self, name: &str, bytes: &[u8]) {
        self.dir.write_file(name, bytes);
    }

    fn read(&self, name: &str) -> Vec<u8> {
        std::fs::read(self.dir.path().join(name)).expect("read fixture")
    }

    fn run(&self, script_name: &str, timeout_seconds: u64) -> RunTermination {
        let mut config = CommonConfig::with_defaults();
        config.timeout_seconds = timeout_seconds;
        config.artifact_root = Some(self.dir.path().join("artifacts"));

        let (sender, receiver) = mpsc::channel();
        let cancel = CancelHandle::new();
        execute_script(
            self.dir.path().join(script_name),
            config,
            Vec::new(),
            sender,
            cancel,
        );

        let messages: Vec<MessageProtocol> = receiver.iter().collect();
        match messages.last() {
            Some(MessageProtocol::Finished(termination)) => termination.clone(),
            other => panic!("expected a Finished message, got {other:?}"),
        }
    }
}

#[test]
fn writable_floppy_stays_byte_identical_across_outcomes() {
    let baseline = minimal_d88(0x24);
    let outcomes: &[(&str, &str)] = &[
        ("pass", "(execution-result 'OK)"),
        ("error", "(execution-result 'ERROR \"deliberate failure\")"),
        ("exit", "(exit 0)"),
        ("emergency-exit", "(emergency-exit 0)"),
        (
            "hard-reset",
            "(reset! machine 'hard) (run-frames! machine 2) (execution-result 'OK)",
        ),
        (
            "restore",
            "(restore-startup! machine) (execution-result 'OK)",
        ),
    ];
    for (tag, tail) in outcomes {
        let workspace = Workspace::new(&format!("identical-{tag}"));
        workspace.write("disk.d88", &baseline);
        let script = format!(
            "(import (scheme base) (scheme process-context) (neetan automation 1))\n\
             (call-with-machine '((model . pc9801vm) (media . ((floppy 0 \"disk.d88\"))))\n\
               (lambda (machine)\n\
                 (run-frames! machine 3)\n\
                 {tail}))\n"
        );
        workspace.write("script.scm", script.as_bytes());
        let termination = workspace.run("script.scm", 60);
        assert!(
            !matches!(termination, RunTermination::CompileError(_))
                && !matches!(termination, RunTermination::Internal(_)),
            "{tag}: unexpected termination {termination:?}"
        );
        assert_eq!(
            workspace.read("disk.d88"),
            baseline,
            "{tag}: baseline fixture must stay byte-identical"
        );
    }
}

#[test]
fn writable_floppy_stays_byte_identical_on_timeout() {
    let baseline = minimal_d88(0x37);
    let workspace = Workspace::new("timeout");
    workspace.write("disk.d88", &baseline);
    let script = "(import (scheme base) (neetan automation 1))\n\
         (call-with-machine '((model . pc9801vm) (media . ((floppy 0 \"disk.d88\"))))\n\
           (lambda (machine) (let loop () (loop))))\n";
    workspace.write("script.scm", script.as_bytes());
    let termination = workspace.run("script.scm", 1);
    assert!(
        matches!(termination, RunTermination::Timeout),
        "expected Timeout, got {termination:?}"
    );
    assert_eq!(
        workspace.read("disk.d88"),
        baseline,
        "baseline fixture must stay byte-identical after a timeout"
    );
}

#[test]
fn writable_floppy_stays_byte_identical_on_cancellation() {
    let baseline = minimal_d88(0x58);
    let workspace = Workspace::new("cancellation");
    workspace.write("disk.d88", &baseline);
    let script = "(import (scheme base) (neetan automation 1))\n\
         (call-with-machine '((model . pc9801vm) (media . ((floppy 0 \"disk.d88\"))))\n\
           (lambda (machine) (let loop () (loop))))\n";
    workspace.write("script.scm", script.as_bytes());

    let mut config = CommonConfig::with_defaults();
    config.timeout_seconds = 60;
    config.artifact_root = Some(workspace.dir.path().join("artifacts"));
    let (sender, receiver) = mpsc::channel();
    let cancel = CancelHandle::new();
    let requester = cancel.clone();
    let request_thread = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        requester.request_cancel();
    });
    execute_script(
        workspace.dir.path().join("script.scm"),
        config,
        Vec::new(),
        sender,
        cancel,
    );
    request_thread.join().expect("join cancellation requester");

    let messages: Vec<MessageProtocol> = receiver.iter().collect();
    let termination = match messages.last() {
        Some(MessageProtocol::Finished(termination)) => termination,
        other => panic!("expected a Finished message, got {other:?}"),
    };
    assert!(
        matches!(termination, RunTermination::Cancelled),
        "expected Cancelled, got {termination:?}"
    );
    assert_eq!(
        workspace.read("disk.d88"),
        baseline,
        "baseline fixture must stay byte-identical after cancellation"
    );
}

#[test]
fn media_info_reports_a_mounted_floppy() {
    let workspace = Workspace::new("info");
    workspace.write("disk.d88", &minimal_d88(0x00));
    let script = "(import (scheme base) (neetan automation 1) (neetan test 1))\n\
         (test-suite \"Media information\"\n\
         (test-case \"reports a mounted floppy\"\n\
         (with-machine (machine '((model . pc9801vm)))\n\
         (media-insert! machine 'floppy 0 \"disk.d88\")\n\
         (let ((info (media-info machine 'floppy 0)))\n\
           (if (not (pair? info)) (fail \"floppy 0 should be mounted\"))\n\
           (if (not (eq? 'floppy (cdr (assq 'type info)))) (fail \"type\"))\n\
           (if (not (= 0 (cdr (assq 'slot info)))) (fail \"slot\"))\n\
           (if (not (equal? \"disk.d88\" (cdr (assq 'source info)))) (fail \"source\"))\n\
           (if (cdr (assq 'write-protected info)) (fail \"write-protected\"))\n\
           (if (cdr (assq 'private info)) (fail \"private\"))\n\
           (set-cdr! (assq 'source info) \"corrupted.d88\")\n\
           (if (not (equal? \"disk.d88\"\n\
                           (alist-ref (media-info machine 'floppy 0) 'source)))\n\
               (fail \"media snapshot mutation escaped\")))\n\
         (if (media-info machine 'floppy 1) (fail \"floppy 1 should be empty\")))))\n";
    workspace.write("script.scm", script.as_bytes());
    assert_completed_ok(&workspace.run("script.scm", 60));
}

#[test]
fn runtime_eject_is_discarded_by_restore_startup() {
    let workspace = Workspace::new("restore-set");
    workspace.write("disk.d88", &minimal_d88(0x00));
    // Declare floppy 0 at startup, eject it at runtime, then restore-startup!
    // must bring the declared set back and forget the runtime eject.
    let script = "(import (scheme base) (neetan automation 1) (neetan test 1))\n\
         (test-suite \"Startup media restoration\"\n\
         (test-case \"restores the startup mount set\"\n\
         (with-machine (machine '((model . pc9801vm) (media . ((floppy 0 \"disk.d88\")))))\n\
         (if (not (pair? (media-info machine 'floppy 0))) (fail \"startup floppy missing\"))\n\
         (media-eject! machine 'floppy 0)\n\
         (if (media-info machine 'floppy 0) (fail \"eject should remove the mount\"))\n\
         (restore-startup! machine)\n\
         (if (not (pair? (media-info machine 'floppy 0))) (fail \"restore should replay startup media\")))))\n";
    workspace.write("script.scm", script.as_bytes());
    assert_completed_ok(&workspace.run("script.scm", 60));
}

#[test]
fn runtime_insert_is_kept_across_hard_reset() {
    let workspace = Workspace::new("hard-reset-set");
    workspace.write("disk.d88", &minimal_d88(0x00));
    // A hard reset retains the current mount set, unlike restore-startup!.
    let script = "(import (scheme base) (neetan automation 1) (neetan test 1))\n\
         (test-suite \"Hard reset media\"\n\
         (test-case \"retains runtime mounts\"\n\
         (with-machine (machine '((model . pc9801vm)))\n\
         (media-insert! machine 'floppy 0 \"disk.d88\")\n\
         (reset! machine 'hard)\n\
         (if (not (pair? (media-info machine 'floppy 0))) (fail \"hard reset should keep the mount\")))))\n";
    workspace.write("script.scm", script.as_bytes());
    assert_completed_ok(&workspace.run("script.scm", 60));
}

#[test]
fn parent_escape_source_is_rejected() {
    let workspace = Workspace::new("escape");
    // The fixture lives above the read root; a "../" source must be rejected.
    let script = "(import (scheme base) (neetan automation 1) (neetan test 1))\n\
         (test-suite \"Parent path isolation\"\n\
         (test-case \"rejects parent path escapes\"\n\
         (with-machine (machine '((model . pc9801vm)))\n\
         (guard (condition ((error-object? condition)\n\
                            (if (not (memq 'neetan/path-escape\n\
                                           (error-object-irritants condition)))\n\
                                (fail \"expected a path-escape error\"))))\n\
           (media-insert! machine 'floppy 0 \"../outside.d88\")\n\
           (fail \"expected a path-escape error\")))))\n";
    workspace.write("script.scm", script.as_bytes());
    assert_completed_ok(&workspace.run("script.scm", 60));
}

#[test]
fn symlink_escape_source_is_rejected() {
    let workspace = Workspace::new("symlink");
    // Place a real fixture outside the workspace and a symlink to it inside.
    let outside = workspace.dir.path().join("outside.d88");
    std::fs::write(&outside, minimal_d88(0x00)).expect("write outside fixture");
    let link = workspace.dir.path().join("scripts");
    std::fs::create_dir_all(&link).ok();
    let script_dir = link;
    // Symlink scripts/link.d88 -> ../outside.d88, then resolve it from the
    // script directory. The no-follow walk must reject the symlinked component.
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, script_dir.join("link.d88")).expect("create symlink");
    let script = "(import (scheme base) (neetan automation 1) (neetan test 1))\n\
         (test-suite \"Symlink isolation\"\n\
         (test-case \"rejects symlink escapes\"\n\
         (with-machine (machine '((model . pc9801vm)))\n\
         (guard (condition ((error-object? condition)\n\
                            (if (not (memq 'neetan/path-escape\n\
                                           (error-object-irritants condition)))\n\
                                (fail \"expected a path-escape error\"))))\n\
           (media-insert! machine 'floppy 0 \"link.d88\")\n\
           (fail \"expected a path-escape error\")))))\n";
    std::fs::write(script_dir.join("script.scm"), script).expect("write script");

    // Run with the script directory (scripts/) as the read root.
    let mut config = CommonConfig::with_defaults();
    config.timeout_seconds = 60;
    config.artifact_root = Some(workspace.dir.path().join("artifacts"));
    let (sender, receiver) = mpsc::channel();
    execute_script(
        script_dir.join("script.scm"),
        config,
        Vec::new(),
        sender,
        CancelHandle::new(),
    );
    let messages: Vec<MessageProtocol> = receiver.iter().collect();
    let termination = match messages.last() {
        Some(MessageProtocol::Finished(termination)) => termination.clone(),
        other => panic!("expected a Finished message, got {other:?}"),
    };
    #[cfg(unix)]
    assert_completed_ok(&termination);
    #[cfg(not(unix))]
    let _ = termination;
}

#[test]
fn hard_disk_cannot_be_ejected() {
    let workspace = Workspace::new("hdd-eject");
    let script = "(import (scheme base) (neetan automation 1) (neetan test 1))\n\
         (test-suite \"Hard disk media\"\n\
         (test-case \"rejects hard disk ejection\"\n\
         (with-machine (machine '((model . pc9801vm)))\n\
         (guard (condition ((error-object? condition)\n\
                            (if (not (memq 'neetan/unsupported\n\
                                           (error-object-irritants condition)))\n\
                                (fail \"expected an unsupported error\"))))\n\
           (media-eject! machine 'hdd 0)\n\
           (fail \"expected an unsupported error\")))))\n";
    workspace.write("script.scm", script.as_bytes());
    assert_completed_ok(&workspace.run("script.scm", 60));
}

#[test]
fn media_save_writes_the_floppy_image() {
    let workspace = Workspace::new("save-floppy");
    let baseline = minimal_d88(0x5A);
    workspace.write("disk.d88", &baseline);
    let script = "(import (scheme base) (neetan automation 1) (neetan test 1))\n\
         (test-suite \"Media save\"\n\
         (test-case \"writes the floppy image\"\n\
         (with-machine (machine '((model . pc9801vm) (media . ((floppy 0 \"disk.d88\")))))\n\
         (run-frames! machine 3)\n\
         (let ((artifact (media-save! machine 'floppy 0 \"checkpoint/saved.d88\")))\n\
           (if (not (equal? \"checkpoint/saved.d88\" (alist-ref artifact 'path)))\n\
               (fail \"path\"))\n\
           (if (not (> (alist-ref artifact 'bytes) 0)) (fail \"bytes\"))))))\n";
    workspace.write("script.scm", script.as_bytes());
    assert_completed_ok(&workspace.run("script.scm", 60));
    assert_eq!(workspace.read("artifacts/checkpoint/saved.d88"), baseline);
    assert_eq!(workspace.read("disk.d88"), baseline);
}

/// Verifies that a compressed floppy mounts under its image format, keeps its changes across a hard
/// reset, saves plain and compressed, and that its host file stays as it was.
#[test]
fn compressed_floppies_mount_reset_and_save() {
    let baseline = blank_floppy_image_bytes(FddType::Hd2, FloppyContainer::D88).unwrap();
    for (compression, ending) in [
        (Compression::Lzip, "lz"),
        (Compression::Gzip, "gz"),
        (Compression::Zstandard, "zst"),
    ] {
        let workspace = Workspace::new(&format!("compressed-{ending}"));
        let compressed = compression.compress(&baseline).unwrap();
        workspace.write(&format!("disk.d88.{ending}"), &compressed);
        let script = format!(
            "(import (scheme base) (neetan automation 1) (neetan test 1))\n\
             (test-suite \"Compressed media\"\n\
             (test-case \"mounts, resets and saves\"\n\
             (with-machine (machine '((model . pc9801vm)\n\
                                      (media . ((floppy 0 \"disk.d88.{ending}\")))))\n\
             (if (not (equal? \"D88\" (alist-ref (media-info machine 'floppy 0) 'format)))\n\
                 (fail \"format\"))\n\
             (media-format! machine 'floppy 0)\n\
             (media-save! machine 'floppy 0 \"before.d88\")\n\
             (reset! machine 'hard)\n\
             (media-save! machine 'floppy 0 \"after.d88\")\n\
             (media-save! machine 'floppy 0 \"after.d88.{ending}\"))))\n"
        );
        workspace.write("script.scm", script.as_bytes());
        assert_completed_ok(&workspace.run("script.scm", 60));
        let before = workspace.read("artifacts/before.d88");
        assert_ne!(before, baseline);
        assert_eq!(workspace.read("artifacts/after.d88"), before);
        let saved = workspace.read(&format!("artifacts/after.d88.{ending}"));
        assert_eq!(compression.decompress(&saved).as_ref(), Ok(&before));
        assert_eq!(workspace.read(&format!("disk.d88.{ending}")), compressed);
    }
}

#[test]
fn saved_media_mounts_as_a_checkpoint() {
    let workspace = Workspace::new("save-checkpoint");
    let save_script = "(import (scheme base) (neetan automation 1) (neetan test 1))\n\
         (test-suite \"Checkpoint creation\"\n\
         (test-case \"saves a formatted hard disk\"\n\
         (with-machine (machine '((model . pc9801vm)))\n\
         (media-create! machine 'hdd 0 'sasi20)\n\
         (media-format! machine 'hdd 0 #f)\n\
         (media-save! machine 'hdd 0 \"install.hdi\"))))\n";
    workspace.write("save.scm", save_script.as_bytes());
    assert_completed_ok(&workspace.run("save.scm", 60));
    let saved = workspace.read("artifacts/install.hdi");

    let load_script = "(import (scheme base) (neetan automation 1) (neetan test 1))\n\
         (test-suite \"Checkpoint use\"\n\
         (test-case \"mounts the saved hard disk\"\n\
         (with-machine (machine '((model . pc9801vm)\n\
                                  (media . ((hdd 0 \"artifacts/install.hdi\")))))\n\
         (if (not (equal? \"HDI\" (alist-ref (media-info machine 'hdd 0) 'format)))\n\
             (fail \"format\"))\n\
         (media-save! machine 'hdd 0 \"copy.hdi\"))))\n";
    workspace.write("load.scm", load_script.as_bytes());
    assert_completed_ok(&workspace.run("load.scm", 60));
    assert_eq!(workspace.read("artifacts/copy.hdi"), saved);
}

/// Runs `expression` on a PC-9801VM with `disk.d88` in floppy 0 and expects
/// it to raise the error kind `kind`.
fn assert_media_raises(tag: &str, expression: &str, kind: &str) {
    let workspace = Workspace::new(tag);
    workspace.write("disk.d88", &minimal_d88(0x00));
    let script = format!(
        "(import (scheme base) (neetan automation 1) (neetan test 1))\n\
         (test-suite \"Media errors\"\n\
         (test-case \"{tag}\"\n\
         (with-machine (machine '((model . pc9801vm) (media . ((floppy 0 \"disk.d88\")))))\n\
         (guard (condition ((error-object? condition)\n\
                            (if (not (memq '{kind}\n\
                                           (error-object-irritants condition)))\n\
                                (fail \"expected a {kind} error\"))))\n\
           {expression}\n\
           (fail \"expected a {kind} error\")))))\n"
    );
    workspace.write("script.scm", script.as_bytes());
    assert_completed_ok(&workspace.run("script.scm", 60));
}

#[test]
fn media_save_rejects_a_mismatched_extension() {
    assert_media_raises(
        "save-extension",
        "(media-save! machine 'floppy 0 \"saved.hdm\")",
        "neetan/argument",
    );
    assert_media_raises(
        "save-compressed-extension",
        "(media-save! machine 'floppy 0 \"saved.hdm.gz\")",
        "neetan/argument",
    );
}

#[test]
fn media_save_rejects_an_empty_slot() {
    assert_media_raises(
        "save-empty",
        "(media-save! machine 'floppy 1 \"saved.d88\")",
        "neetan/argument",
    );
}

#[test]
fn media_save_rejects_read_only_media() {
    assert_media_raises(
        "save-read-only",
        "(media-save! machine 'cdrom 0 \"saved.cue\")",
        "neetan/unsupported",
    );
}

#[test]
fn media_save_rejects_a_path_escape() {
    assert_media_raises(
        "save-escape",
        "(media-save! machine 'floppy 0 \"../saved.d88\")",
        "neetan/path-escape",
    );
}

#[test]
fn media_move_keeps_the_formatted_image_of_a_floppy() {
    let workspace = Workspace::new("move-blank");
    let script = "(import (scheme base) (neetan automation 1) (neetan test 1))\n\
         (test-suite \"Media move\"\n\
         (test-case \"moves a formatted blank floppy\"\n\
         (with-machine (machine '((model . pc9801vm)))\n\
         (media-create! machine 'floppy 1 '|2hd|)\n\
         (media-format! machine 'floppy 1)\n\
         (media-save! machine 'floppy 1 \"before.d88\")\n\
         (let ((info (media-move! machine 'floppy 1 0)))\n\
           (if (not (= 0 (alist-ref info 'slot))) (fail \"slot\"))\n\
           (if (not (equal? \"D88\" (alist-ref info 'format))) (fail \"format\")))\n\
         (if (media-info machine 'floppy 1) (fail \"floppy 1 should be empty\"))\n\
         (if (not (equal? \"blank:2hd.d88\" (alist-ref (media-info machine 'floppy 0) 'source)))\n\
             (fail \"source\"))\n\
         (run-frames! machine 3)\n\
         (media-save! machine 'floppy 0 \"after.d88\"))))\n";
    workspace.write("script.scm", script.as_bytes());
    assert_completed_ok(&workspace.run("script.scm", 60));
    let before = workspace.read("artifacts/before.d88");
    assert_eq!(workspace.read("artifacts/after.d88"), before);
    assert_ne!(before, vec![0u8; before.len()]);
}

#[test]
fn media_move_keeps_the_source_of_a_fixture() {
    let workspace = Workspace::new("move-fixture");
    let baseline = minimal_d88(0x6B);
    workspace.write("disk.d88", &baseline);
    let script = "(import (scheme base) (neetan automation 1) (neetan test 1))\n\
         (test-suite \"Media move\"\n\
         (test-case \"moves a fixture floppy\"\n\
         (with-machine (machine '((model . pc9801vm) (media . ((floppy 0 \"disk.d88\")))))\n\
         (media-move! machine 'floppy 0 1)\n\
         (if (media-info machine 'floppy 0) (fail \"floppy 0 should be empty\"))\n\
         (if (not (equal? \"disk.d88\" (alist-ref (media-info machine 'floppy 1) 'source)))\n\
             (fail \"source\"))\n\
         (media-save! machine 'floppy 1 \"moved.d88\"))))\n";
    workspace.write("script.scm", script.as_bytes());
    assert_completed_ok(&workspace.run("script.scm", 60));
    assert_eq!(workspace.read("artifacts/moved.d88"), baseline);
    assert_eq!(workspace.read("disk.d88"), baseline);
}

#[test]
fn media_move_is_kept_across_hard_reset() {
    let workspace = Workspace::new("move-hard-reset");
    let script = "(import (scheme base) (neetan automation 1) (neetan test 1))\n\
         (test-suite \"Media move\"\n\
         (test-case \"keeps the moved floppy across a hard reset\"\n\
         (with-machine (machine '((model . pc9801vm)))\n\
         (media-create! machine 'floppy 1 '|2hd|)\n\
         (media-format! machine 'floppy 1)\n\
         (media-save! machine 'floppy 1 \"before.d88\")\n\
         (media-move! machine 'floppy 1 0)\n\
         (reset! machine 'hard)\n\
         (if (media-info machine 'floppy 1) (fail \"floppy 1 should stay empty\"))\n\
         (media-save! machine 'floppy 0 \"after.d88\"))))\n";
    workspace.write("script.scm", script.as_bytes());
    assert_completed_ok(&workspace.run("script.scm", 60));
    assert_eq!(
        workspace.read("artifacts/after.d88"),
        workspace.read("artifacts/before.d88")
    );
}

#[test]
fn media_move_rejects_the_same_slot() {
    assert_media_raises(
        "move-same",
        "(media-move! machine 'floppy 0 0)",
        "neetan/argument",
    );
}

#[test]
fn media_move_rejects_a_slot_out_of_range() {
    assert_media_raises(
        "move-range",
        "(media-move! machine 'floppy 0 2)",
        "neetan/argument",
    );
}

#[test]
fn media_move_rejects_an_empty_source() {
    assert_media_raises(
        "move-empty",
        "(media-move! machine 'floppy 1 0)",
        "neetan/argument",
    );
}

#[test]
fn media_move_rejects_an_occupied_target() {
    assert_media_raises(
        "move-occupied",
        "(begin (media-insert! machine 'floppy 1 \"disk.d88\")\n\
                (media-move! machine 'floppy 0 1))",
        "neetan/argument",
    );
}

#[test]
fn media_move_rejects_a_hard_disk() {
    assert_media_raises(
        "move-hdd",
        "(begin (media-create! machine 'hdd 0 'sasi20)\n\
                (media-move! machine 'hdd 0 1))",
        "neetan/unsupported",
    );
}

#[test]
fn media_move_rejects_a_single_slot_type() {
    assert_media_raises(
        "move-cdrom",
        "(media-move! machine 'cdrom 0 0)",
        "neetan/unsupported",
    );
}
