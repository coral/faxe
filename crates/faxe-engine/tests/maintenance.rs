//! Deletion, cleanup, tolerance of damaged records, and access from a second process.
use faxe_engine::{
    Cancellation, Client, Credentials, Destination, DocumentInput, DocumentOptions, Engine,
    EngineRuntime, Error, ExportStatus, FaxRequest, JobState, Password, PreparedDocument,
    ReceiveSettings, ReceivedFax, ReceptionOutcome, SipProfile, SipTransport, Uuid,
};
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[derive(Default)]
struct Keychain {
    deleted: Mutex<Vec<Uuid>>,
}
impl Credentials for Keychain {
    fn password(&self, _: Uuid) -> faxe_engine::Result<Option<Password>> {
        Ok(None)
    }
    fn save_password(&self, _: Uuid, password: &Password) -> faxe_engine::Result<()> {
        assert_ne!(password.expose(), "panic", "simulated keychain crash");
        Ok(())
    }
    fn delete_password(&self, profile: Uuid) -> faxe_engine::Result<()> {
        self.deleted.lock().unwrap().push(profile);
        Ok(())
    }
}

fn profile() -> SipProfile {
    SipProfile {
        id: Uuid::new_v4(),
        name: "Local fixture".into(),
        server: "127.0.0.1".into(),
        port: 5060,
        transport: SipTransport::Udp,
        username: "fixture".into(),
        auth_username: None,
        register: false,
        outbound_proxy: None,
        audio_playout_delay_ms: 200,
        station_id: "FIXTURE".into(),
        automatic_nat: true,
        stun_server: None,
        sending_mode: Default::default(),
    }
}

fn prepare(engine: &Engine, directory: &Path) -> faxe_engine::Result<PreparedDocument> {
    let source = directory.join("page.png");
    image::GrayImage::from_pixel(10, 10, image::Luma([255]))
        .save(&source)
        .unwrap();
    engine.documents().prepare(
        DocumentInput {
            paths: vec![source],
            options: DocumentOptions::default(),
        },
        &Cancellation::default(),
        |_| {},
    )
}

fn received(folder: &Path) -> ReceivedFax {
    ReceivedFax {
        id: Uuid::new_v4(),
        profile_id: None,
        profile_name: "Fixture".into(),
        caller: "Caller".into(),
        destination: String::new(),
        peer: String::new(),
        tiff_path: None,
        arrived_at: chrono::Utc::now(),
        filename_stem: "2026-01-01_00-00-00".into(),
        finished_at: Some(chrono::Utc::now()),
        options: ReceiveSettings {
            folder: Some(folder.to_owned()),
            ..Default::default()
        },
        confirmed_pages: 1,
        recovered_pages: 1,
        transport: None,
        outcome: ReceptionOutcome::Received,
        result: None,
        recovery: None,
        export: ExportStatus::Published {
            path: folder.join("delivered.pdf"),
        },
        partial_page_preservation_available: true,
    }
}

#[test]
fn profiles_jobs_and_receptions_can_be_deleted() -> TestResult {
    let directory = tempfile::tempdir()?;
    let data = directory.path().join("data");
    let keychain = Arc::new(Keychain::default());
    let engine = Engine::open(data.clone(), keychain.clone(), None)?;
    let profile = profile();
    engine.save_profile(&profile)?;
    engine.save_destination(&Destination {
        id: Uuid::new_v4(),
        name: "Office".into(),
        address: "1234".into(),
        profile_id: profile.id,
    })?;
    let job = engine.enqueue(FaxRequest {
        profile_id: profile.id,
        destination: "1234".into(),
        mode: Default::default(),
        document: prepare(&engine, directory.path())?,
    })?;
    assert!(
        engine.remove_profile(profile.id).is_err(),
        "a profile with a queued fax must stay"
    );
    engine.cancel(job.id)?;
    engine.remove_job(job.id)?;
    assert!(engine.snapshot()?.jobs.is_empty());
    assert!(matches!(engine.remove_job(job.id), Err(Error::NotFound(_))));

    engine.remove_profile(profile.id)?;
    let snapshot = engine.snapshot()?;
    assert!(snapshot.profiles.is_empty() && snapshot.destinations.is_empty());
    drop(engine);
    assert_eq!(*keychain.deleted.lock().unwrap(), [profile.id]);

    // A reception as an earlier run left it: a record, a spool, a delivered PDF.
    let fax = received(directory.path());
    let delivered = directory.path().join("delivered.pdf");
    std::fs::write(&delivered, b"pdf")?;
    let spool = data.join("inbox").join(fax.id.to_string());
    std::fs::create_dir_all(&spool)?;
    std::fs::write(spool.join("fax.tiff"), b"tiff")?;
    let orphan = data.join("inbox").join(Uuid::new_v4().to_string());
    std::fs::create_dir_all(&orphan)?;
    rusqlite::Connection::open(data.join("faxe.sqlite3"))?.execute(
        "INSERT INTO received_faxes(id,arrived,data) VALUES (?1,?2,?3)",
        rusqlite::params![
            fax.id.to_string(),
            fax.arrived_at.to_rfc3339(),
            serde_json::to_string(&fax)?
        ],
    )?;
    let engine = Engine::open(data, keychain, None)?;
    assert!(!orphan.exists(), "spools without a record are reclaimed");
    assert!(spool.is_dir());
    assert_eq!(engine.snapshot()?.inbox.len(), 1);
    engine.remove_reception(fax.id)?;
    assert!(engine.snapshot()?.inbox.is_empty());
    assert!(!spool.exists());
    assert!(delivered.is_file(), "the delivered PDF belongs to the user");
    Ok(())
}

#[test]
fn unreadable_records_are_skipped_instead_of_blocking_startup() -> TestResult {
    let directory = tempfile::tempdir()?;
    let data = directory.path().join("data");
    let engine = Engine::open(data.clone(), Arc::new(Keychain::default()), None)?;
    let profile = profile();
    engine.save_profile(&profile)?;
    let job = engine.enqueue(FaxRequest {
        profile_id: profile.id,
        destination: "1234".into(),
        mode: Default::default(),
        document: prepare(&engine, directory.path())?,
    })?;
    drop(engine);

    let connection = rusqlite::Connection::open(data.join("faxe.sqlite3"))?;
    let junk = r#"{"written_by":"a newer version"}"#;
    connection.execute(
        "INSERT INTO jobs(id,created,status,data) VALUES (?1,'2000-01-01T00:00:00Z','queued',?2)",
        [Uuid::new_v4().to_string(), junk.to_string()],
    )?;
    connection.execute(
        "INSERT INTO profiles(id,data) VALUES (?1,?2)",
        [Uuid::new_v4().to_string(), junk.to_string()],
    )?;
    let lost = Uuid::new_v4();
    connection.execute(
        "INSERT INTO received_faxes(id,arrived,data) VALUES (?1,'2000-01-01T00:00:00Z',?2)",
        [lost.to_string(), junk.to_string()],
    )?;
    drop(connection);
    let spool = data.join("inbox").join(lost.to_string());
    std::fs::create_dir_all(&spool)?;

    let engine = Engine::open(data, Arc::new(Keychain::default()), None)?;
    let snapshot = engine.snapshot()?;
    assert_eq!(snapshot.profiles.len(), 1);
    assert!(snapshot.inbox.is_empty());
    assert_eq!(snapshot.jobs.len(), 1);
    assert_eq!(snapshot.jobs[0].id, job.id);
    assert!(matches!(snapshot.jobs[0].state, JobState::Queued));
    assert!(
        spool.is_dir(),
        "an unreadable record still protects its files"
    );
    Ok(())
}

#[test]
fn unused_prepared_documents_are_reclaimed_once_stale() -> TestResult {
    let directory = tempfile::tempdir()?;
    let data = directory.path().join("data");
    let engine = Engine::open(data.clone(), Arc::new(Keychain::default()), None)?;
    let profile = profile();
    engine.save_profile(&profile)?;
    let (queued, abandoned, recent) = (
        prepare(&engine, directory.path())?,
        prepare(&engine, directory.path())?,
        prepare(&engine, directory.path())?,
    );
    engine.enqueue(FaxRequest {
        profile_id: profile.id,
        destination: "1234".into(),
        mode: Default::default(),
        document: queued.clone(),
    })?;
    let documents = engine.documents();
    drop(engine);
    let interrupted = data.join("spool").join("preparing-crashed");
    std::fs::create_dir(&interrupted)?;
    let month_ago = SystemTime::now() - Duration::from_secs(30 * 24 * 3600);
    for id in [queued.id, abandoned.id] {
        let path = documents.fax_path(id);
        std::fs::File::open(path.parent().unwrap())?.set_modified(month_ago)?;
    }
    std::fs::File::open(&interrupted)?.set_modified(month_ago)?;

    let engine = Engine::open(data, Arc::new(Keychain::default()), None)?;
    let documents = engine.documents();
    assert!(
        documents.load(queued.id).is_ok(),
        "a queued fax keeps its document"
    );
    assert!(
        documents.load(recent.id).is_ok(),
        "a fresh document may still be queued"
    );
    assert!(documents.load(abandoned.id).is_err());
    assert!(!interrupted.exists());
    Ok(())
}

#[test]
fn a_second_process_works_through_the_running_engine() -> TestResult {
    let directory = tempfile::tempdir()?;
    let data = directory.path().join("data");
    assert!(matches!(Client::open(&data), Err(Error::NotFound(_))));
    let engine = Engine::open(data.clone(), Arc::new(Keychain::default()), None)?;
    assert!(matches!(
        Engine::open(data.clone(), Arc::new(Keychain::default()), None),
        Err(Error::InUse)
    ));
    let document = prepare(&engine, directory.path())?;

    let mut client = Client::open(&data)?;
    let profile = profile();
    client.save_profile(&profile)?;
    assert_eq!(client.profiles()?.len(), 1);
    let job = client.enqueue(FaxRequest {
        profile_id: profile.id,
        destination: "1234".into(),
        mode: Default::default(),
        document,
    })?;
    // The owner's live view changed too, not just the database.
    assert_eq!(engine.snapshot()?.jobs[0].id, job.id);
    client.cancel(job.id)?;
    assert!(matches!(
        client.job(job.id)?.state,
        JobState::Cancelled { .. }
    ));
    let error = client.cancel(job.id).unwrap_err();
    assert!(error.to_string().contains("no longer queued"), "{error}");
    assert_eq!(client.clear_queue()?, 1);
    assert!(engine.snapshot()?.jobs.is_empty());
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_panicking_background_task_fails_alone() -> TestResult {
    let directory = tempfile::tempdir()?;
    let runtime = EngineRuntime::open(
        directory.path().join("data"),
        Arc::new(Keychain::default()),
        None,
    )?;
    let handle = runtime.handle();
    let profile = profile();
    let result = handle
        .save_profile_with_password(profile.clone(), Some(Password::new("panic".into())))
        .await;
    assert!(matches!(result, Err(Error::Panicked(_))), "{result:?}");
    assert!(handle.view().profiles.is_empty());

    handle
        .save_profile_with_password(profile, Some(Password::new("secret".into())))
        .await?;
    assert_eq!(handle.view().profiles.len(), 1);
    runtime.shutdown().await?;
    Ok(())
}
