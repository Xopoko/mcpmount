use std::ffi::{OsStr, OsString};

use mcpfs_vfs::{Descriptor, InodeKind, MountOptions, ROOT, ToolStatus, parse_mount};

use super::*;
use crate::protocol::payload;
use crate::{RUN_FAILED, RUN_SUCCEEDED};

fn status(output: [u8; 4]) -> i32 {
    i32::from_le_bytes(output)
}

#[test]
fn wait_times_out_and_only_waits_with_a_slot_then_close_signals_cancellation() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let exchange = Arc::new(Exchange::new());
    let budget = ByteBudget::with_byte_limit(4096);
    let slot = Semaphore::new(1);
    let parse_slots = Arc::new(Semaphore::new(1));
    let (observed, cancelled) = oneshot::channel();
    exchange
        .state
        .lock()
        .unwrap()
        .call
        .append(&frame(b"{}"), &budget)
        .unwrap();
    assert_eq!(
        exchange.start(
            runtime.handle(),
            &budget,
            parse_slots.clone(),
            |_, cancel| async move {
                cancel.await.unwrap();
                observed.send(()).unwrap();
                Ok(failure("closed".into()))
            }
        ),
        Ok(0)
    );
    assert_eq!(
        exchange.start(runtime.handle(), &budget, parse_slots, |_, _| async {
            unreachable!()
        }),
        Err(ProtocolError::AlreadyRun.into())
    );

    let held = slot.try_acquire().unwrap();
    let start = std::time::Instant::now();
    assert_eq!(exchange.wait(u32::MAX, &slot), Ok(0));
    assert!(start.elapsed() < Duration::from_millis(u64::from(MAX_WAIT_MS)));
    drop(held);

    let start = std::time::Instant::now();
    assert_eq!(exchange.wait(u32::MAX, &slot), Ok(0));
    assert!(start.elapsed() >= Duration::from_millis(u64::from(MAX_WAIT_MS)));
    assert!(start.elapsed() < Duration::from_secs(2));
    assert_eq!(slot.available_permits(), 1);

    exchange.close();
    runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(2), cancelled)
            .await
            .unwrap()
            .unwrap()
    });
    assert_eq!(exchange.wait(0, &slot), Err(ControlError::Closed));
}

#[test]
fn wait_wakes_for_completed_result() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let slot = Semaphore::new(1);
    let parse_slots = Arc::new(Semaphore::new(1));
    let budget = ByteBudget::with_byte_limit(4096);
    let exchange = Arc::new(Exchange::new());
    exchange
        .state
        .lock()
        .unwrap()
        .call
        .append(&frame(b"{}"), &budget)
        .unwrap();
    assert_eq!(
        exchange.start(
            runtime.handle(),
            &budget,
            parse_slots,
            |args, _| async move {
                assert!(args.is_empty());
                Ok(ToolOutput {
                    bytes: b"true".to_vec(),
                    status: ToolStatus::Json,
                })
            }
        ),
        Ok(0)
    );
    assert_eq!(exchange.wait(MAX_WAIT_MS, &slot), Ok(RUN_SUCCEEDED));
    assert_eq!(
        payload(&exchange.state.lock().unwrap().call.next().unwrap()).unwrap(),
        b"true"
    );
}

#[test]
fn run_defers_parsing_and_invalid_input_keeps_its_diagnostic_at_the_budget_limit() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let exchange = Arc::new(Exchange::new());
    let budget = ByteBudget::with_byte_limit(2);
    let parse_slots = Arc::new(Semaphore::new(1));
    let held = parse_slots.try_acquire().unwrap();
    let wait = Semaphore::new(1);
    assert_eq!(
        exchange.wait(MAX_WAIT_MS, &wait),
        Err(ProtocolError::NotReady.into())
    );
    exchange
        .state
        .lock()
        .unwrap()
        .call
        .append(&frame(b"[]"), &budget)
        .unwrap();
    assert_eq!(
        exchange.start(
            runtime.handle(),
            &budget,
            parse_slots.clone(),
            |_, _| async { unreachable!() }
        ),
        Ok(0)
    );
    assert_eq!(exchange.wait(0, &wait), Ok(0));
    drop(held);
    assert_eq!(exchange.wait(MAX_WAIT_MS, &wait), Ok(RUN_FAILED));
    let mut buffer = [0; FRAME];
    assert_eq!(exchange.next(&mut buffer), Ok(FRAME));
    let error = serde_json::from_slice::<Value>(payload(&buffer).unwrap()).unwrap();
    assert_eq!(error["error"]["message"], "expected a JSON object");
    assert_eq!(exchange.next(&mut buffer), Ok(FRAME));
    assert!(payload(&buffer).unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mounted_descriptor_and_invocation_use_the_same_open_context() {
    assert_eq!(
        [DESCRIBE, APPEND, RUN, WAIT, NEXT],
        [
            0x8D4D_61C0,
            0x8D4D_61C4,
            0x8D4D_61C8,
            0x8D4D_61CC,
            0x8D4D_61D0
        ]
    );
    let exe = if cfg!(windows) { "python" } else { "python3" };
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/mcp_server.py");
    let args = [
        OsString::from("stdio://"),
        "mountpoint".into(),
        "--".into(),
        exe.into(),
        fixture.into_os_string(),
        "--modern".into(),
    ];
    let (_, servers, _) = parse_mount(&args).unwrap();
    let (vfs, sessions) = Vfs::connect(
        servers,
        MountOptions::windows(Arc::from(&b"MZ shim"[..])),
        None,
    )
    .await
    .unwrap();
    let tools = vfs.lookup(ROOT, OsStr::new("Tools")).unwrap();
    let ino = vfs
        .lookup(tools.ino, OsStr::new("DO_STUFF.EXE"))
        .unwrap()
        .ino;
    assert_eq!(vfs.inode_kind(ino), Ok(InodeKind::Tool));
    let fh = vfs.open(ino).await.unwrap().fh;
    assert_eq!(vfs.read(ino, fh, 0, 16).unwrap().as_ref(), b"MZ shim");
    let control = OpenControl::new(
        vfs.clone(),
        ino,
        fh,
        Handle::current(),
        ByteBudget::with_byte_limit(1024 * 1024),
        Arc::new(Semaphore::new(1)),
        Arc::new(Semaphore::new(1)),
    )
    .unwrap();
    let mut buffer = [0; FRAME];
    let mut descriptor = Vec::new();
    loop {
        assert_eq!(
            control.control(
                DESCRIBE,
                &(descriptor.len() as u32).to_le_bytes(),
                &mut buffer
            ),
            Ok(FRAME)
        );
        let chunk = payload(&buffer).unwrap();
        if chunk.is_empty() {
            break;
        }
        descriptor.extend_from_slice(chunk);
    }
    let Descriptor::Tool {
        version,
        name,
        command,
        ..
    } = serde_json::from_slice(&descriptor).unwrap()
    else {
        panic!("expected tool descriptor")
    };
    assert_eq!(
        (version, name.as_str(), command.as_str()),
        (1, "do_stuff", "do_stuff.exe")
    );
    assert_eq!(
        control.control(DESCRIBE, b"", &mut buffer),
        Err(ControlError::InvalidBuffer)
    );
    assert_eq!(
        control.control(NEXT, b"", &mut buffer),
        Err(ProtocolError::NotReady.into())
    );
    let mut result = [0; 4];
    assert_eq!(
        control.control(WAIT, &MAX_WAIT_MS.to_le_bytes(), &mut result),
        Err(ProtocolError::NotReady.into())
    );
    assert_eq!(control.control(APPEND, &frame(b"{}"), &mut []), Ok(0));
    assert_eq!(control.control(RUN, b"", &mut result), Ok(4));
    assert_eq!(status(result), 0);
    for _ in 0..8 {
        assert_eq!(
            control.control(WAIT, &MAX_WAIT_MS.to_le_bytes(), &mut result),
            Ok(4)
        );
        if status(result) != 0 {
            break;
        }
    }
    assert_eq!(status(result), RUN_SUCCEEDED);
    assert_eq!(control.control(NEXT, b"", &mut buffer), Ok(FRAME));
    assert_eq!(payload(&buffer).unwrap(), b"{}");
    assert_eq!(control.control(NEXT, b"", &mut buffer), Ok(FRAME));
    assert!(payload(&buffer).unwrap().is_empty());
    assert_eq!(
        control.control(RUN, b"", &mut result),
        Err(ProtocolError::AlreadyRun.into())
    );
    control.close();
    assert_eq!(
        control.control(DESCRIBE, &[0; 4], &mut buffer),
        Err(ControlError::Closed)
    );
    assert!(vfs.release(ino, fh));
    sessions.shutdown().await.unwrap();
}
