//! Exercise the packaged host against the actual candidate binaries. The
//! Python smoke suite separately checks framing and worker cancellation.
use super::*;
use std::{
    net::TcpListener,
    process::{Command, Stdio},
};

#[test]
#[ignore = "requires the release workflow's driver artifacts"]
fn host_with_release_workers() {
    let dir = std::path::PathBuf::from(std::env::var_os("DBDELVE_WORKER_DIR").unwrap());
    assert!(dir.is_absolute());
    let available = |id: &str| {
        dir.join(format!("{id}-linux-{}", std::env::consts::ARCH))
            .is_file()
    };
    let mut checked = 0;
    for id in Engine::ALL
        .into_iter()
        .filter_map(Engine::driver_id)
        .filter(|id| available(id))
    {
        let binary = dir.join(format!("{id}-linux-{}", std::env::consts::ARCH));
        let output = Command::new(binary).arg("--driver-check").output().unwrap();
        assert!(output.status.success());
        assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), id);
        checked += 1;
    }
    assert!(checked > 0);
    let tmp = tempfile::tempdir().unwrap();
    if available("turso") {
        let path = tmp.path().join("data.db");
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE t (n INTEGER PRIMARY KEY, s TEXT);
             WITH RECURSIVE r(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM r WHERE n<1234)
             INSERT INTO t SELECT n, 'λ' FROM r;",
            )
            .unwrap();
        let path = path.to_str().unwrap();
        let db = Turso::open(path, 15).unwrap();
        let agent = Turso::open_query_only(path, 15).unwrap();
        assert!(agent.query("DELETE FROM t", Fetch::default()).is_err());
        let tab = db.alongside().unwrap();
        let result = tab
            .query("SELECT s, NULL, n FROM t ORDER BY n", Fetch::default())
            .unwrap();
        assert_eq!(result.rows.len(), 1234);
        assert_eq!(result.rows[1233].get(0), Some("λ"));
        assert_eq!(result.rows[1233].get(1), None);
        assert_eq!(result.rows[1233].get(2), Some("1234"));
        db.catalog().unwrap();
        paused_export(&tab, &db);
        #[cfg(not(feature = "native-turso"))]
        {
            let main = crate::db::Connection::Turso(db.clone());
            assert!(!main.lost_after_query(true, true));
            tab.disconnect_for_test();
            assert!(main.lost_after_query(true, true));
        }
        drop((tab, agent, db));

        // Immediately reopen a file whose last session held a write lock.
        // The next connection must see a rollback and be able to write,
        // whether it shares the worker or arrives during process teardown.
        for _ in 0..4 {
            let session = Turso::open(path, 15).unwrap();
            let row = session
                .query("SELECT s FROM t WHERE n = 1", Fetch::default())
                .unwrap();
            assert_eq!(row.rows[0].get(0), Some("λ"));
            session.query("BEGIN", Fetch::default()).unwrap();
            session
                .query(
                    "UPDATE t SET s = 'uncommitted' WHERE n = 1",
                    Fetch::default(),
                )
                .unwrap();
        }
    }

    let reserve = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = reserve.local_addr().unwrap();
    let mut server = ServerConfig {
        host: addr.ip().to_string(),
        port: Some(addr.port()),
        database: "0".into(),
        sslmode: SslMode::Disable,
        statement_timeout: 10,
        ..Default::default()
    };
    // Invalid credentials or a refused connection should produce a driver
    // error, never a protocol mismatch or an unexpected child exit.
    let refused = |err: DbError| {
        assert!(!err.message.is_empty());
        assert_ne!(err.message, protocol().message);
        assert!(!err.message.contains("driver disconnected"), "{err:?}");
    };
    if available("snowflake") {
        refused(
            Snowflake::open(&SnowflakeConfig {
                account: "test".into(),
                user: "test".into(),
                database: "test".into(),
                host: Some(server.host.clone()),
                private_key: tmp.path().join("missing.pem").display().to_string(),
                ..Default::default()
            })
            .err()
            .unwrap(),
        );
    }
    if available("mongodb") {
        refused(
            MongoDb::open(&MongoConfig {
                server: server.clone(),
                options: "tls=true".into(),
                ..Default::default()
            })
            .err()
            .unwrap(),
        );
    }
    drop(reserve);
    if available("oracle") {
        let config = ServerConfig {
            user: "probe".into(),
            database: "FREEPDB1".into(),
            ..server.clone()
        };
        refused(oracle::Connection::open(&config).err().unwrap());
    }
    if available("databricks") {
        refused(
            databricks::Connection::open(&DatabricksConfig::default())
                .err()
                .unwrap(),
        );
    }
    if available("clickhouse") {
        refused(ClickHouse::open(&server).err().unwrap());
    }
    if available("redis") {
        use ring::rand::{SecureRandom, SystemRandom};
        struct Server(std::process::Child);
        impl Drop for Server {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let mut key = [0; 16];
        SystemRandom::new().fill(&mut key).unwrap();
        server.password = u128::from_ne_bytes(key).to_string();
        let mut redis = Server(
            Command::new("redis-server")
                .arg("-")
                .current_dir(tmp.path())
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        writeln!(
            redis.0.stdin.take().unwrap(),
            "bind 127.0.0.1\nport {}\nrequirepass {}\nsave \"\"\nappendonly no",
            addr.port(),
            server.password
        )
        .unwrap();
        for _ in 0..100 {
            assert!(redis.0.try_wait().unwrap().is_none());
            if std::net::TcpStream::connect(addr).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let db = Redis::open(&server).unwrap();
        db.ping().unwrap();
        db.query("SET probe hello", Fetch::default()).unwrap();
        let other = db.on_database("db1").unwrap();
        assert_eq!(
            other.query("GET probe", Fetch::default()).unwrap().rows[0].get(0),
            None
        );
        assert_eq!(
            db.query_bound("GET probe", Fetch::default()).unwrap().rows[0].get(0),
            Some("hello")
        );

        // Simulate a protocol mismatch after a real write. An undecodable
        // success is an unknown outcome, and the host must not retry it.
        let session = Session::server("redis", &server, redis::DEFAULT_PORT).unwrap();
        let error = session
            .simple::<u64>("query", ("INCR counter",))
            .unwrap_err();
        assert!(error.lost_reply());
        assert!(session.is_lost());
        assert!(session.ping().is_err());
        assert_eq!(
            db.query("GET counter", Fetch::default()).unwrap().rows[0].get(0),
            Some("1")
        );
    }
}

// A slow file writer can stop draining its feed indefinitely. Another tab
// must still get a reply from the same worker before the writer resumes.
fn paused_export(export: &Turso, sibling: &Turso) {
    use std::{sync::mpsc, thread, time::Instant};
    let feed = Feed::bounded(64);
    thread::scope(|scope| {
        let query = scope.spawn(|| {
            export.query(
                "SELECT a.n FROM t a CROSS JOIN t b LIMIT 8192",
                Fetch {
                    feed: Some(&feed),
                    ..Default::default()
                },
            )
        });
        let started = Instant::now();
        let mut rows = 0;
        while rows == 0 && !query.is_finished() && started.elapsed() < Duration::from_secs(5) {
            rows += feed.take().rows.len();
            thread::sleep(Duration::from_millis(1));
        }
        thread::sleep(Duration::from_millis(100));
        let paused = rows > 0 && !query.is_finished();
        let (send, receive) = mpsc::channel();
        scope.spawn(move || {
            let _ = send.send(sibling.query("SELECT 7", Fetch::default()));
        });
        let probe = receive.recv_timeout(Duration::from_secs(5));
        // Always drain before asserting so failure cannot strand a scoped thread.
        while !query.is_finished() {
            rows += feed.take().rows.len();
            thread::sleep(Duration::from_millis(1));
        }
        query.join().unwrap().unwrap();
        rows += feed.take().rows.len();
        assert!(paused);
        assert_eq!(rows, 8192);
        assert_eq!(probe.unwrap().unwrap().rows[0].get(0), Some("7"));
    });
}
