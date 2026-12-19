use super::*;
use crate::client_manager::{
    request_manager::{Http3Request, Http3RequestPrep, RequestChannel},
    uploads::{Connection, Lease, Uploads},
};

fn start(
    fixture: &Fixture,
    pool: &Uploads,
    conn: &Connection<'_>,
    stream: u64,
    data: Vec<u8>,
) -> (PreparedResponse, Lease) {
    let prepared = fixture.prepare(false);
    let owner = prepared.registration();
    let lease = pool.reserve(&owner, data).unwrap();
    owner
        .bind(&(stream, "conn".into()), owner.generation())
        .unwrap();
    conn.opened(&owner, stream, "conn");
    (prepared, lease)
}

#[test]
fn memory_body_is_borrowed_and_fin_survives_short_writes() {
    for size in [0, 1, 8191, 8192, 8193, 16384, 100000] {
        let f = Fixture::new();
        let channel = RequestChannel::new();
        let queue = channel.get_queue();
        let conn = queue.uploads.connection(1);
        let prepared = f.prepare(false);
        let reg = prepared.registration();
        let mut builder =
            Http3RequestPrep::new(Some("127.0.0.1:443".parse().unwrap()), Uuid::new_v4());
        let data: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
        let original = data.as_ptr() as usize;
        builder.post_data("/test".into(), data);
        let (mut parts, _, _) = builder.build().unwrap();
        let lease = channel.get_head().reserve_data(&mut parts, &reg).unwrap();
        assert_eq!(lease.is_none(), size == 0);
        assert!(
            matches!(parts.as_slice(), [Http3RequestPrep::Header(h)] if h.is_end() == (size == 0))
        );
        reg.bind(&(0, "conn".into()), 1).unwrap();
        conn.opened(&reg, 0, "conn");
        let mut offset = 0;
        let mut finished = 0;
        let mut calls = 0;
        while offset < size {
            let progress = conn.drive("conn", |id, bytes, fin| {
                assert_eq!(id, 0);
                assert_eq!(bytes.as_ptr() as usize, original + offset);
                assert_eq!(bytes.len(), (size - offset).min(8192));
                assert_eq!(fin, offset + bytes.len() == size);
                calls += 1;
                let n = match calls % 4 {
                    1 => 0,
                    2 => 1,
                    3 => bytes.len() / 2,
                    _ => bytes.len(),
                };
                for (i, &v) in bytes[..n].iter().enumerate() {
                    assert_eq!(v, ((offset + i) % 251) as u8);
                }
                offset += n;
                finished += usize::from(fin && n == bytes.len());
                Ok(n)
            });
            assert!(progress || calls % 4 == 1 || calls % 4 == 3);
            assert!(calls < 1000);
        }
        assert_eq!(finished, usize::from(size != 0));
        assert!(!conn.drive("conn", |_, _, _| panic!()));
        assert_eq!(queue.drain_stale("done"), 0);
    }
}

#[test]
fn parked_upload_does_not_block_control_or_writable_sibling() {
    let f = Fixture::new();
    let channel = RequestChannel::new();
    let queue = channel.get_queue();
    let pool = &queue.uploads;
    let conn = pool.connection(1);
    let _a = start(&f, pool, &conn, 0, vec![1; 100000]);
    let _b = start(&f, pool, &conn, 4, vec![2; 100000]);
    let mut ids = Vec::new();
    assert!(conn.drive("conn", |id, _, _| {
        ids.push(id);
        Ok(usize::from(id == 4))
    }));
    assert_eq!(ids, [0, 4]);
    let (sender, _) = bounded(1);
    assert!(channel
        .get_head()
        .send_request((Http3Request::CloseStream { stream_id: 0 }, sender))
        .is_ok());
    assert!(matches!(
        queue.next_request(false),
        Some((Http3Request::CloseStream { stream_id: 0 }, _))
    ));
    assert!(!conn.drive("conn", |_, _, _| Ok(0)));
    for expected in [0, 4, 0, 4] {
        assert!(conn.drive("conn", |id, _, _| {
            assert_eq!(id, expected);
            Ok(1)
        }));
    }
}

#[test]
fn purge_prevents_late_open_and_reinsertion_even_during_write() {
    let f = Fixture::new();
    let pool = Uploads::default();
    let conn = pool.connection(1);
    let p = f.prepare(false);
    let _lease = pool.reserve(&p.registration(), vec![1]).unwrap();
    assert_eq!(pool.clear(), 1);
    assert!(p.registration().bind(&(0, "conn".into()), 1).is_err());
    let _a = start(&f, &pool, &conn, 0, vec![42; 9000]);
    assert!(conn.drive("conn", |_, _, _| {
        std::thread::scope(|s| s.spawn(|| assert_eq!(pool.clear(), 1)).join().unwrap());
        Ok(7)
    }));
    assert!(!conn.drive("conn", |_, _, _| panic!()));
    assert_eq!(pool.clear(), 0);
}

#[test]
fn old_connection_cannot_write_or_retire_a_reused_stream() {
    let f = Fixture::new();
    let pool = Uploads::default();
    let one = pool.connection(1);
    let (p, lease) = start(&f, &pool, &one, 0, vec![1]);
    let old = p
        .into_waiter(&(0, "conn".into()))
        .unwrap()
        .hold_upload(Some(lease));
    f.epoch.fetch_add(1, Ordering::AcqRel);
    f.generation.fetch_add(1, Ordering::AcqRel);
    f.table.lock().unwrap().clear();
    let two = pool.connection(2);
    let _new = start(&f, &pool, &two, 0, vec![2]);
    assert!(!one.drive("conn", |_, _, _| panic!()));
    one.finished(0, "conn");
    drop(old);
    drop(one);
    assert!(!two.drive("wrong", |_, _, _| panic!()));
    {
        let _held = f.table.lock().unwrap();
        assert!(!two.drive("conn", |_, _, _| panic!()));
    }
    assert!(two.drive("conn", |_, bytes, fin| {
        assert!(fin);
        assert_eq!(bytes, [2]);
        Ok(1)
    }));
}

#[test]
fn timeout_waiter_drop_and_terminal_failure_do_not_leave_suffixes() {
    for action in 0..4 {
        let f = Fixture::new();
        let pool = Uploads::default();
        let conn = pool.connection(1);
        let (p, lease) = start(&f, &pool, &conn, 0, vec![7; 9000]);
        let waiter = p
            .into_waiter(&(0, "conn".into()))
            .unwrap()
            .hold_upload(Some(lease));
        assert!(conn.drive("conn", |_, _, _| Ok(1)));
        match action {
            0 => drop(waiter),
            1 => assert!(waiter.wait_response_with_timeout(Duration::ZERO).is_err()),
            2 => assert!(!conn.drive("conn", |_, _, _| Err(()))),
            _ => f.controller.switch_off(),
        }
        assert!(!conn.drive("conn", |_, _, _| panic!()));
        assert_eq!(pool.clear(), 0);
    }
}

#[test]
fn in_flight_and_spare_capacity_count_against_both_admission_limits() {
    let f = Fixture::new();
    let pool = Uploads::default();
    let conn = pool.connection(1);
    let mut data = Vec::with_capacity(96 * 1024 * 1024);
    data.push(9);
    let p = f.prepare(false);
    let _a = start(&f, &pool, &conn, 0, data);
    assert!(conn.drive("conn", |_, _, _| {
        assert!(pool.reserve(&p.registration(), vec![1]).is_err());
        Ok(1)
    }));
    let mut leases: Vec<_> = (0..32)
        .map(|_| {
            let work = f.prepare(false);
            let lease = pool.reserve(&work.registration(), vec![1]).unwrap();
            (work, lease)
        })
        .collect();
    assert!(pool.reserve(&p.registration(), vec![1]).is_err());
    drop(leases.pop());
    assert!(pool.reserve(&p.registration(), vec![1]).is_ok());
}

#[test]
fn cancelled_waiters_do_not_accumulate_or_reset_a_finished_write() {
    for streamable in [false, true] {
        let f = Fixture::new();
        let pool = Uploads::default();
        let conn = pool.connection(1);
        for i in 0..96 {
            let ids = (4 * i, "conn".to_owned());
            let prepared = f.prepare(streamable);
            let owner = prepared.registration();
            let lease = pool.reserve(&owner, vec![1; 16_384]).unwrap();
            let mut watch = conn.opened(&owner, ids.0, &ids.1).unwrap();
            owner.bind(&ids, 1).unwrap();
            let waiter = prepared.into_waiter(&ids).unwrap().hold_upload(Some(lease));
            let complete = (i & 2) != 0;
            assert!(conn.drive("conn", |_, b, _| Ok(if complete { b.len() } else { 1 })));
            if complete {
                assert!(conn.drive("conn", |_, b, fin| {
                    assert!(fin);
                    Ok(b.len())
                }));
            }
            let table = (i & 4 != 0).then(|| f.table.lock().unwrap());
            if i & 1 == 0 {
                assert!(waiter.wait_response_with_timeout(Duration::ZERO).is_err());
            }
            drop(waiter);
            let mut resets = Vec::new();
            let durable = complete && streamable;
            assert_eq!(
                watch.retain(|stream| resets.push(stream)),
                table.is_some() && !durable
            );
            drop(table);
            assert!(!watch.retain(|_| panic!("duplicate reset")));
            if complete {
                assert!(resets.is_empty());
            } else {
                assert_eq!(resets, [ids.0]);
            }
            let mut responses = f.table.lock().unwrap();
            assert_eq!(responses.remove(&ids).is_some(), durable);
            assert!(responses.is_empty());
            assert_eq!(pool.clear(), 0);
        }
    }
}

#[test]
fn early_response_releases_the_write_half_once_but_keeps_the_reply() {
    for mode in 0..4 {
        let f = Fixture::new();
        let pool = Uploads::default();
        let conn = pool.connection(1);
        for id in (0..48).step_by(4) {
            let ids = (id, "conn".to_owned());
            let prepared = f.prepare(false);
            let owner = prepared.registration();
            let lease = pool.reserve(&owner, vec![7; 16384]).unwrap();
            let mut watch = conn.opened(&owner, id, "conn").unwrap();
            owner.bind(&ids, 1).unwrap();
            if mode & 1 != 0 {
                assert!(conn.drive("conn", |_, _, _| Ok(1)));
            }
            conn.finished(id, "conn");
            conn.finished(id, "conn");
            let mut resets = Vec::new();
            if mode & 2 == 0 {
                assert!(watch.retain(|stream| resets.push(stream)));
            }
            assert!(f.table.lock().unwrap().contains_key(&ids));
            let waiter = prepared.into_waiter(&ids).unwrap().hold_upload(Some(lease));
            assert!(!conn.drive("conn", |_, _, _| panic!("sent after reply")));
            drop(waiter);
            assert!(!watch.retain(|stream| resets.push(stream)));
            assert!(!watch.retain(|_| panic!("duplicate reset")));
            assert_eq!(resets, [id]);
            assert!(f.table.lock().unwrap().is_empty());
        }
    }
}
