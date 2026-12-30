use super::*;

use crate::platform::clipboard_image::isolated_tests::{
    require_isolated_station, rich_formats, TestFiles,
};
use std::{
    io::{BufRead, BufReader, Write},
    os::windows::process::CommandExt,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::atomic::Ordering::Acquire,
};
use windows::{core::PCWSTR, Win32::UI::WindowsAndMessaging::*};

fn read_isolated_payload() -> BufferPayload {
    BufferPayload::from_read(clipboard_image::read_clipboard_rich_manual()).unwrap()
}

fn publish_isolated_payload(payload: &BufferPayload, expected: Option<u32>) -> Result<u32, String> {
    let empty = ClipFormats::default();
    let result = match payload {
        BufferPayload::Text { text, formats } => match expected {
            Some(seq) => clipboard_image::copy_clip_formats_if_seq(
                text,
                formats.as_deref().unwrap_or(&empty),
                seq,
            ),
            None => clipboard_image::copy_clip_formats(text, formats.as_deref().unwrap_or(&empty)),
        },
        BufferPayload::Image {
            png,
            source_path,
            formats,
        } => match expected {
            Some(seq) => clipboard_image::copy_image_formats_if_seq(
                png,
                source_path.as_deref(),
                formats.as_deref().unwrap_or(&empty),
                false,
                seq,
            ),
            None => clipboard_image::copy_image_formats(
                png,
                source_path.as_deref(),
                formats.as_deref().unwrap_or(&empty),
                false,
            ),
        },
    };
    if let Ok(seq) = result.as_ref() {
        assert_eq!(
            *seq,
            desktop::clipboard_seq(),
            "publication must return the final revision after CloseClipboard"
        );
        assert_restored_sequence();
    }
    result
}

fn assert_restored_sequence() {
    assert_eq!(desktop::SELF_CLIPBOARD_SEQ.load(Acquire), desktop::clipboard_seq(),
        "self-write marker must identify the final sequence, including automatically synthesized formats");
}

#[test]
#[ignore = "real clipboard test; use tools/verify-clipboard.ps1 in an isolated window station"]
fn isolated_clipboard_slots_save_and_replay_without_replacing_system_clipboard() {
    require_isolated_station();
    let fixture = TestFiles::new();
    let files = fixture.create_list();
    let mut original_formats = rich_formats();
    original_formats.files = files.clone();
    let original = BufferPayload::Text {
        text: "隔离站原剪贴板内容 😀".into(),
        formats: Some(Arc::new(original_formats)),
    };
    publish_isolated_payload(&original, None).unwrap();
    assert_eq!(read_isolated_payload(), original);

    let png = clipboard_image::encode_rgba_png(1, 1, &[220, 9, 120, 127]).unwrap();
    let entries = [
        BufferPayload::Text {
            text: "独立槽 1 富文本".into(),
            formats: Some(Arc::new(rich_formats())),
        },
        BufferPayload::Text {
            text: files.join("\n"),
            formats: Some(Arc::new(ClipFormats {
                files,
                ..Default::default()
            })),
        },
        BufferPayload::Image {
            png,
            source_path: None,
            formats: None,
        },
    ];
    let mut slots = BufferSlots::default();
    for (index, expected) in entries.iter().enumerate() {
        // The isolated fixture publishes a selection directly through Win32. No input is
        // injected into another window: only the actual clipboard transaction is tested.
        let backup = ClipboardBackup::capture(|_| false).unwrap();
        assert_eq!(desktop::clipboard_seq(), backup.sequence());
        let selected_seq = publish_isolated_payload(expected, Some(backup.sequence())).unwrap();
        let selected = read_isolated_payload();
        assert_eq!(&selected, expected);
        slots.set(index, selected).unwrap();
        assert_eq!(selected_seq, desktop::clipboard_seq());
        assert!(
            backup.restore_if_current(selected_seq).unwrap(),
            "original clipboard was not restored after saving a slot"
        );
        assert_restored_sequence();
        assert_eq!(read_isolated_payload(), original);
    }
    for (index, expected) in entries.iter().enumerate() {
        assert_eq!(slots.get(index), Some(expected));
        let backup = ClipboardBackup::capture(|_| false).unwrap();
        let seq =
            publish_isolated_payload(slots.get(index).unwrap(), Some(backup.sequence())).unwrap();
        assert_eq!(&read_isolated_payload(), expected);
        assert!(
            backup.restore_if_current(seq).unwrap(),
            "original clipboard was not restored after replaying a slot"
        );
        assert_restored_sequence();
        assert_eq!(read_isolated_payload(), original);
    }

    let replacement = BufferPayload::Text {
        text: "独立槽 2 新内容".into(),
        formats: None,
    };
    slots.set(1, replacement.clone()).unwrap();
    assert_eq!(slots.get(0), Some(&entries[0]));
    assert_eq!(slots.get(1), Some(&replacement));
    assert_eq!(slots.get(2), Some(&entries[2]));
}

#[test]
#[ignore = "real clipboard test; use tools/verify-clipboard.ps1 in an isolated window station"]
fn isolated_clipboard_slots_new_copy_wins_and_original_image_restores() {
    require_isolated_station();
    let original = BufferPayload::Image {
        png: clipboard_image::encode_rgba_png(2, 1, &[20, 80, 130, 255, 123, 212, 9, 96]).unwrap(),
        source_path: None,
        formats: Some(Arc::new(rich_formats())),
    };
    let temporary = BufferPayload::Text {
        text: "临时槽内容".into(),
        formats: None,
    };
    publish_isolated_payload(&original, None).unwrap();
    assert_eq!(read_isolated_payload(), original);
    let backup = ClipboardBackup::capture(|_| false).unwrap();
    let seq = publish_isolated_payload(&temporary, Some(backup.sequence())).unwrap();
    assert_eq!(read_isolated_payload(), temporary);
    assert_eq!(seq, desktop::clipboard_seq());
    assert!(backup.restore_if_current(seq).unwrap());
    assert_restored_sequence();
    assert_eq!(
        read_isolated_payload(),
        original,
        "backup must preserve original image and rich formats"
    );

    let backup = ClipboardBackup::capture(|_| false).unwrap();
    let seq = publish_isolated_payload(&temporary, Some(backup.sequence())).unwrap();
    // Model an unrelated copy arriving while the temporary slot contents are published.
    let user_text = "期间用户的新复制 👤";
    let user_copy = BufferPayload::Text {
        text: user_text.into(),
        formats: None,
    };
    let newer_seq = desktop::copy_with_sequence(user_text).unwrap();
    assert_eq!(newer_seq, desktop::clipboard_seq());
    assert_restored_sequence();
    assert_ne!(newer_seq, seq);
    assert!(!backup.restore_if_current(seq).unwrap());
    assert_eq!(desktop::clipboard_seq(), newer_seq);
    assert_eq!(read_isolated_payload(), user_copy);

    // Both the plain/rich and image publishers reject an obsolete revision before EmptyClipboard.
    assert!(publish_isolated_payload(&temporary, Some(seq)).is_err());
    assert!(publish_isolated_payload(&original, Some(seq)).is_err());
    assert_eq!(desktop::clipboard_seq(), newer_seq);
    assert_eq!(read_isolated_payload(), user_copy);
}

struct SelectionOwner(HWND);

impl SelectionOwner {
    fn new() -> Self {
        let window = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(desktop::wide("Static").as_ptr()),
                PCWSTR(desktop::wide("GlobalUndoSyntheticSelectionOwner").as_ptr()),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )
        }
        .unwrap();
        assert_ne!(window, desktop::clipboard_hwnd());
        Self(window)
    }

    fn publish(&self, text: &str) -> u32 {
        unsafe {
            let data = desktop::alloc_wide_global(&desktop::wide(text)).unwrap();
            OpenClipboard(Some(self.0)).unwrap();
            let result = EmptyClipboard().and_then(|()| SetClipboardData(13, Some(HANDLE(data.0))));
            if result.is_err() {
                let _ = GlobalFree(Some(data));
            }
            CloseClipboard().unwrap();
            result.unwrap();
            assert_eq!(GetClipboardOwner().unwrap(), self.0);
            GetClipboardSequenceNumber()
        }
    }
}

impl Drop for SelectionOwner {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.0);
        }
    }
}

const SELECTION_TEXT: &str = "目标程序选区";
const NEWER_TEXT: &str = "目标窗口后来复制的文字";
const CHILD_STATION: &str = "GU_TEST_SELECTION_OWNER_STATION";

fn selection_child_main(station: &str) {
    assert_eq!(std::env::var(CHILD_STATION).as_deref(), Ok(station));
    let owner = SelectionOwner::new();
    let input = std::io::stdin().lock();
    let mut output = std::io::stdout().lock();
    for command in input.lines() {
        let command = command.unwrap();
        let text = match command.as_str() {
            "selection" => SELECTION_TEXT,
            "newer" => NEWER_TEXT,
            _ => break,
        };
        writeln!(output, "GU_SELECTION_READY:{}", owner.publish(text)).unwrap();
        output.flush().unwrap();
    }
}

struct SelectionChild {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl SelectionChild {
    fn new(station: &str) -> Self {
        // The subprocess runs the same ignored test in fixture mode. It inherits the
        // isolated desktop and additionally verifies the exact parent station name before writing.
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "platform::buffers::isolated_win32_tests::isolated_clipboard_slots_selection_owner_and_revision_guards", "--nocapture"])
            .env(CHILD_STATION, station)
            .stdin(Stdio::piped()).stdout(Stdio::piped()).creation_flags(0x08000000)
            .spawn().unwrap();
        Self {
            input: child.stdin.take().unwrap(),
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
        }
    }

    fn publish(&mut self, command: &str) -> u32 {
        writeln!(self.input, "{command}").unwrap();
        self.input.flush().unwrap();
        let mut line = String::new();
        loop {
            line.clear();
            assert_ne!(
                self.output.read_line(&mut line).unwrap(),
                0,
                "selection fixture ended before publishing"
            );
            if let Some((_, seq)) = line.split_once("GU_SELECTION_READY:") {
                let seq: u32 = seq.trim().parse().unwrap();
                assert_eq!(desktop::clipboard_seq(), seq);
                assert_eq!(
                    desktop::pid(desktop::value(unsafe { GetClipboardOwner().unwrap() })),
                    self.child.id()
                );
                return seq;
            }
        }
    }
}

impl Drop for SelectionChild {
    fn drop(&mut self) {
        let _ = writeln!(self.input, "quit");
        let _ = self.input.flush();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
#[ignore = "real clipboard test; use tools/verify-clipboard.ps1 in an isolated window station"]
fn isolated_clipboard_slots_selection_owner_and_revision_guards() {
    let station = require_isolated_station();
    if std::env::var_os(CHILD_STATION).is_some() {
        selection_child_main(&station);
        return;
    }
    let mut owner = SelectionChild::new(&station);
    let original = "原剪贴板文字";
    desktop::copy_with_sequence(original).unwrap();

    // A different process owns this Win32 clipboard. Exercise the selection-owner
    // validation without global Ctrl+C or activating any desktop window.
    let mut backup = ClipboardBackup::capture(|_| false).unwrap();
    let seq = owner.publish("selection");
    let pid = owner.child.id();
    let wrong_pid = std::process::id();
    assert_ne!(pid, wrong_pid);
    assert!(clipboard_image::read_selection_clipboard(seq, wrong_pid, 0, &|_| false).is_err());
    assert!(!backup
        .restore_selection_if_current(seq, wrong_pid, 0)
        .unwrap());
    assert_eq!(desktop::read_clipboard().unwrap(), SELECTION_TEXT);
    assert_eq!(desktop::clipboard_seq(), seq);
    let (read, copied_seq) =
        clipboard_image::read_selection_clipboard(seq, pid, 0, &|_| false).unwrap();
    assert!(
        matches!(read, clipboard_image::RichClipboardRead::Text { text, .. } if text == SELECTION_TEXT)
    );
    assert!(backup
        .restore_selection_if_current(copied_seq, pid, 0)
        .unwrap());
    assert_restored_sequence();
    assert_eq!(desktop::read_clipboard().unwrap(), original);

    let backup = ClipboardBackup::capture(|_| false).unwrap();
    let seq = owner.publish("selection");
    assert!(
        !backup.restore_if_current(seq).unwrap(),
        "own-publisher restoration must reject a different clipboard owner"
    );
    assert_eq!(desktop::read_clipboard().unwrap(), SELECTION_TEXT);

    let mut backup = ClipboardBackup::capture(|_| false).unwrap();
    let seq = owner.publish("selection");
    let newer_seq = owner.publish("newer");
    assert_ne!(seq, newer_seq);
    assert!(!backup.restore_selection_if_current(seq, pid, 0).unwrap());
    assert_eq!(desktop::clipboard_seq(), newer_seq);
    assert_eq!(desktop::read_clipboard().unwrap(), NEWER_TEXT);
}
