//! Cross-process COM feasibility probe for synthetic UIA providers only.
use super::*;
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use windows::{
    core::Param,
    Win32::System::Com::{
        Marshal::{CoMarshalInterface, CoReleaseMarshalData, CoUnmarshalInterface, IMarshal},
        StructuredStorage::CreateStreamOnHGlobal,
    },
    Win32::UI::Shell::SHCreateMemStream,
};

const MAX_PACKET: usize = 64 * 1024;
const MAX_REQUEST: u64 = 1_000_000;
const STAGE: &str = "GLOBALUNDO_TEST_MARSHAL_STAGE";
struct MarshalPacket(IStream, bool);
impl MarshalPacket {
    fn marshal<T: Interface>(value: &T, flags: MSHLFLAGS) -> (Self, Vec<u8>)
    where
        for<'a> &'a T: Param<IUnknown>,
    {
        unsafe {
            let (stream, mut size, mut read) = (SHCreateMemStream(None).unwrap(), 0, 0);
            let marshaler = value.cast::<IMarshal>().and_then(|m| {
                m.GetUnmarshalClass(
                    &T::IID,
                    Some(value.as_raw()),
                    MSHCTX_LOCAL.0 as u32,
                    None,
                    flags.0 as u32,
                )
            });
            eprintln!("marshal_iid={:?} unmarshal_class={marshaler:?}", T::IID);
            CoMarshalInterface(
                &stream,
                &T::IID,
                value,
                MSHCTX_LOCAL.0 as u32,
                None,
                flags.0 as u32,
            )
            .unwrap();
            stream.Seek(0, STREAM_SEEK_END, Some(&mut size)).unwrap();
            assert!((1..=MAX_PACKET as u64).contains(&size));
            stream.Seek(0, STREAM_SEEK_SET, None).unwrap();
            let mut bytes = vec![0; size as usize];
            stream
                .Read(bytes.as_mut_ptr().cast(), size as u32, Some(&mut read))
                .ok()
                .unwrap();
            assert_eq!(u64::from(read), size);
            (Self(stream, true), bytes)
        }
    }
}
impl Drop for MarshalPacket {
    fn drop(&mut self) {
        if !self.1 {
            return;
        }
        let res = unsafe {
            self.0
                .Seek(0, STREAM_SEEK_SET, None)
                .and_then(|_| CoReleaseMarshalData(&self.0))
        };
        eprintln!("marshal_release={res:?}");
        if !thread::panicking() {
            res.unwrap();
        }
    }
}
#[derive(Serialize, Deserialize)]
struct Request {
    window: isize,
    pid: u32,
    started: u64,
    runtime_id: String,
    element: Vec<u8>,
    pattern: Vec<u8>,
    value_pattern: bool,
}
fn unmarshal<T: Interface>(bytes: &[u8]) -> windows::core::Result<T> {
    assert!((1..=MAX_PACKET).contains(&bytes.len()));
    unsafe { CoUnmarshalInterface(&SHCreateMemStream(Some(bytes)).ok_or(E_OUTOFMEMORY)?) }
}
fn log_unmarshal<T: Interface>(bytes: &[u8], ok_tag: &str, err_tag: &str) -> Option<T> {
    match unmarshal(bytes) {
        Ok(v) => {
            eprintln!("{ok_tag}");
            Some(v)
        }
        Err(e) => {
            eprintln!("{err_tag}={:#010x}", e.code().0 as u32);
            None
        }
    }
}

#[test]
#[ignore = "Child for the hidden cross-process COM marshaling probe"]
fn hidden_marshal_receiver() {
    let Some(stage) = std::env::var_os(STAGE) else {
        return;
    };
    let mut raw = Vec::new();
    std::io::stdin()
        .lock()
        .take(MAX_REQUEST + 1)
        .read_to_end(&mut raw)
        .unwrap();
    assert!(raw.len() as u64 <= MAX_REQUEST);
    let req: Request = serde_json::from_slice(&raw).unwrap();
    if stage == "control" {
        with_test_uia(|_| unsafe {
            let stream: IStream = unmarshal(&req.element).expect("ordinary COM stream unmarshal");
            let (mut byte, mut count) = (0u8, 0);
            stream
                .Read((&mut byte as *mut u8).cast(), 1, Some(&mut count))
                .ok()
                .unwrap();
            assert_eq!((count, byte), (1, 42));
            eprintln!("control_read");
        });
        return;
    }
    assert_eq!(
        (
            desktop::pid(req.window),
            desktop::process_started_at(req.pid)
        ),
        (req.pid, Some(req.started))
    );
    assert!(!unsafe { IsWindowVisible(desktop::hwnd(req.window)) }.as_bool());
    eprintln!("request_received");
    if stage == "before-unmarshal" {
        thread::sleep(Duration::from_secs(15));
        panic!("parent did not terminate the probe receiver");
    }
    with_test_uia(|uia| {
        if stage == "fresh-client" {
            let target = Fixture::target_for(&uia, req.window, req.pid, 2);
            assert_eq!(target.runtime_id, req.runtime_id);
            assert_eq!(
                uia.read_departed(&target, || true),
                Some(("x".repeat(17), false))
            );
            eprintln!("fresh_client_read");
            return;
        }
        let el = log_unmarshal::<IUIAutomationElement>(
            &req.element,
            "element_unmarshal_ok",
            "element_unmarshal_failed",
        );
        let pat_log = |b| {
            if req.value_pattern {
                log_unmarshal(b, "pattern_unmarshaled", "pattern_unmarshal_failed").map(Kind::Value)
            } else {
                log_unmarshal(b, "pattern_unmarshaled", "pattern_unmarshal_failed").map(Kind::Text)
            }
        };
        let kind = (stage != "partial-unmarshal").then(|| pat_log(&req.pattern));
        let Some(el) = el else { return };
        if let Some(None) = kind {
            return;
        }
        assert_eq!(
            unsafe { runtime(&el) }.as_deref(),
            Some(req.runtime_id.as_str())
        );
        eprintln!("element_unmarshaled");
        let Some(Some(kind)) = kind else {
            thread::sleep(Duration::from_secs(15));
            panic!("parent did not terminate the probe receiver");
        };
        let target = make_target(
            &uia,
            WindowIdentity {
                window: req.window,
                pid: req.pid,
                started: req.started,
            },
            String::new(),
            req.runtime_id,
            el,
            kind,
        );
        let started = Instant::now();
        let res = uia.read_departed(&target, || started.elapsed() < Duration::from_secs(6));
        if stage == "post-password" {
            assert!(res.is_none());
        } else {
            assert_eq!(
                res,
                Some((
                    if req.value_pattern {
                        "前合成末次删除后".into()
                    } else {
                        "x".repeat(17)
                    },
                    false
                ))
            );
            eprintln!("verified_read");
        }
    });
}

#[test]
#[ignore = "Hidden UIA cross-process marshal and cleanup feasibility probe"]
fn hidden_uia_process_marshal_lifecycle() {
    with_test_uia(|uia| {
        let root = artifact_dir("uia-marshal");
        let (provider, window) =
            TimeoutFixtureProcess::spawn(root.join("provider"), "held-post-password");
        let text_target = provider.target(&uia);
        assert_eq!(
            uia.read_departed(&text_target, || true),
            Some(("x".repeat(17), false))
        );
        let values = Fixture::spawn(3, true, None);
        let (val_el, val_pat) = unsafe {
            let el = uia
                .raw_walker
                .GetFirstChildElement(
                    &uia.automation
                        .ElementFromHandle(desktop::hwnd(values.window))
                        .unwrap(),
                )
                .unwrap();
            (
                el.clone(),
                el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                    .unwrap(),
            )
        };
        let control_stream = unsafe {
            let s = CreateStreamOnHGlobal(HGLOBAL::default(), true).unwrap();
            s.Write((&42u8 as *const u8).cast(), 1, None).ok().unwrap();
            s.Seek(0, STREAM_SEEK_SET, None).unwrap();
            s
        };
        for stage in [
            "control",
            "fresh-client",
            "before-unmarshal",
            "partial-unmarshal",
            "text",
            "value",
            "text-normal",
            "value-normal",
            "post-password",
        ] {
            let (value, normal) = (stage.starts_with("value"), stage.ends_with("-normal"));
            let flags = if normal {
                MSHLFLAGS_NORMAL
            } else {
                MSHLFLAGS_TABLESTRONG
            };
            let (el, target_win, (mut pat, pat_bytes)) = if value {
                (
                    &val_el,
                    values.window,
                    MarshalPacket::marshal(&val_pat, flags),
                )
            } else {
                let Kind::Text(p) = &text_target.kind else {
                    unreachable!()
                };
                (
                    &text_target.element,
                    window,
                    MarshalPacket::marshal(p, flags),
                )
            };
            let (mut pkt, el_bytes) = if stage == "control" {
                MarshalPacket::marshal(&control_stream, flags)
            } else {
                MarshalPacket::marshal(el, flags)
            };
            let pid = desktop::pid(target_win);
            let json = serde_json::to_vec(&Request {
                window: target_win,
                pid,
                started: desktop::process_started_at(pid).unwrap(),
                runtime_id: unsafe { runtime(el).unwrap() },
                element: el_bytes,
                pattern: pat_bytes,
                value_pattern: value,
            })
            .unwrap();
            assert!(json.len() as u64 <= MAX_REQUEST);
            let (mut recv, stderr) = TimeoutFixtureProcess::spawn_logged(
                root.join(stage),
                Some("receiver"),
                child_test!("hidden_marshal_receiver"),
                None,
                Some((STAGE, stage)),
                true,
            );
            if stage == "post-password" {
                provider.arm();
            }
            recv.child.stdin.take().unwrap().write_all(&json).unwrap();
            let started = Instant::now();
            let marker = match stage {
                "before-unmarshal" => Some("request_received"),
                "partial-unmarshal" => Some("element_unmarshaled"),
                _ => None,
            };
            loop {
                let log = fs::read_to_string(&stderr).unwrap_or_default();
                let post_blocked = stage == "post-password"
                    && provider.dir.join("entered").is_file()
                    && started.elapsed() >= Duration::from_secs(6);
                if marker.is_some_and(|m| log.contains(m)) || post_blocked {
                    if post_blocked {
                        assert!(!provider.dir.join("returned").exists());
                    }
                    recv.child.kill().unwrap();
                    recv.child.wait().unwrap();
                    if post_blocked {
                        assert!(
                            desktop::pid(window) == provider.child.id()
                                && !provider.dir.join("returned").exists()
                                && !log.contains("verified_read")
                        );
                    }
                    break;
                }
                if let Some(status) = recv.child.try_wait().unwrap() {
                    assert!(status.success(), "{stage} receiver exited early: {log}");
                    assert!(
                        if stage == "control" {
                            log.contains("control_read")
                        } else if stage == "fresh-client" {
                            log.contains("fresh_client_read")
                        } else {
                            log.contains("verified_read") || log.contains("unmarshal_failed=")
                        },
                        "{stage}: {log}"
                    );
                    break;
                }
                assert!(
                    started.elapsed() < Duration::from_secs(9),
                    "{stage} receiver stalled: {log}"
                );
                thread::sleep(Duration::from_millis(20));
            }
            let (receiver_ms, log) = (
                started.elapsed().as_millis(),
                fs::read_to_string(stderr).unwrap(),
            );
            let el_ok = log.contains("element_unmarshal_ok");
            let pat_ok = log.contains("pattern_unmarshaled");
            let transfer_ok = if stage == "control" {
                log.contains("control_read")
            } else {
                log.contains("verified_read")
            };
            let unmarshal_err = log
                .lines()
                .find(|l| l.contains("unmarshal_failed="))
                .unwrap_or("none")
                .to_owned();
            if normal {
                pkt.1 = !el_ok;
                pat.1 = !pat_ok;
            }
            let rel = Instant::now();
            drop((pkt, pat));
            let release_ms = rel.elapsed().as_millis();
            let sender_inproc_ok = if stage == "post-password" {
                true
            } else {
                uia.read_departed(&text_target, || true) == Some(("x".repeat(17), false))
            };
            let outcome = if stage == "fresh-client" {
                format!("fresh_client_read_ok={}", log.contains("fresh_client_read"))
            } else {
                format!("transfer_ok={transfer_ok} unmarshal_err={unmarshal_err}")
            };
            println!(
                "stage={stage} {outcome} marshal_release_ok=true sender_inproc_ok={sender_inproc_ok} receiver_ms={receiver_ms} release_ms={release_ms}"
            );
            print!("{log}");
            if stage == "control" {
                assert!(
                    transfer_ok,
                    "control COM IStream cross-process transfer must read back known byte 42"
                );
            } else if stage == "fresh-client" {
                assert!(log.contains("fresh_client_read"));
            } else if stage == "post-password" && log.contains("unmarshal_failed=") {
                assert!(!provider.dir.join("entered").exists());
                fs::remove_file(provider.dir.join("arm")).unwrap();
                assert_eq!(
                    uia.read_departed(&text_target, || true),
                    Some(("x".repeat(17), false))
                );
                println!("sender_read_recovered=true");
                let departed = text_target.marshal_departed().unwrap();
                assert_eq!(
                    thread::spawn(move || {
                        crate::backend::read_departed_on_worker(departed, &|| true)
                    })
                    .join()
                    .unwrap(),
                    Some(("x".repeat(17), false))
                );
                println!("sender_worker_read_recovered=true");
            } else if matches!(stage, "text" | "value" | "text-normal" | "value-normal")
                && !transfer_ok
            {
                // Do not conflate process exit 0 with cross-process UIA transfer success:
                // explicitly verify cleanup and fallback in-process reading while reporting the COM error.
                assert!(
                    unmarshal_err.contains("0x80004005"),
                    "{stage}: unexpected unmarshal error (expected verified_read or known E_FAIL 0x80004005): {log}"
                );
                assert!(
                    sender_inproc_ok,
                    "{stage}: sender in-process UIA fallback must still read known text"
                );
                println!("stage={stage} cross_process_uia_transfer=UNSUPPORTED_IN_ENV(0x80004005) fallback_inproc=OK");
            }
        }
        provider.release();
    });
}

#[test]
#[ignore = "Strict cross-process UIA COM transfer assertion; fails with 0x80004005 on Windows UIA client proxies"]
fn hidden_uia_process_marshal_strict_transfer() {
    with_test_uia(|uia| {
        let root = artifact_dir("uia-marshal-strict");
        let (provider, window) =
            TimeoutFixtureProcess::spawn(root.join("provider"), "held-post-password");
        let text_target = provider.target(&uia);
        let Kind::Text(pat) = &text_target.kind else {
            unreachable!()
        };
        let (pkt, el_bytes) = MarshalPacket::marshal(&text_target.element, MSHLFLAGS_TABLESTRONG);
        let (pat_pkt, pat_bytes) = MarshalPacket::marshal(pat, MSHLFLAGS_TABLESTRONG);
        let pid = desktop::pid(window);
        let json = serde_json::to_vec(&Request {
            window,
            pid,
            started: desktop::process_started_at(pid).unwrap(),
            runtime_id: unsafe { runtime(&text_target.element).unwrap() },
            element: el_bytes,
            pattern: pat_bytes,
            value_pattern: false,
        })
        .unwrap();
        let (mut recv, stderr) = TimeoutFixtureProcess::spawn_logged(
            root.join("strict"),
            Some("receiver"),
            child_test!("hidden_marshal_receiver"),
            None,
            Some((STAGE, "text")),
            true,
        );
        recv.child.stdin.take().unwrap().write_all(&json).unwrap();
        let status = recv.child.wait().unwrap();
        let log = fs::read_to_string(stderr).unwrap_or_default();
        drop((pkt, pat_pkt));
        provider.release();
        assert!(
            status.success() && log.contains("verified_read"),
            "cross-process UIA COM transfer did NOT read back known text in this Windows environment: {log}"
        );
    });
}
