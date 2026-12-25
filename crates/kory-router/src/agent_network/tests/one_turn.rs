//! A session its host opened for one turn: a message is acknowledged once its
//! agent read it, and is withdrawn when the session ends first.

use super::*;

struct OneTurn(TestInbox);

impl Inbox for OneTurn {
    async fn metadata(&self) -> Option<Metadata> {
        self.0.metadata().await
    }

    fn accept(&self, message: &Value) -> Result<(), Refusal> {
        self.0.accept(message)
    }

    fn one_turn(&self) -> bool {
        true
    }

    fn outcome(&self, message_id: &str) -> Option<(&'static str, String)> {
        read_outcome(&self.0.store.lock().unwrap(), &self.0.sid, message_id)
    }

    fn end_unread(&self, message_ids: &BTreeSet<String>) {
        withdraw_unread(&self.0.store.lock().unwrap(), &self.0.sid, message_ids);
    }
}

struct Job {
    _root: tempfile::TempDir,
    fake: Fake,
    source: Arc<Source>,
    session: Session,
    address: String,
    stop: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl Job {
    async fn start(refuse_stream: bool) -> Self {
        let root = tempfile::tempdir().unwrap();
        let (fake, source) = fake_source(root.path(), "source").await;
        fake.state.lock().unwrap().refuse_stream = refuse_stream;
        let session = Session::new();
        let inbox = OneTurn(TestInbox {
            store: session.store.clone(),
            sid: session.sid.clone(),
            meta: session.meta.clone(),
            accepted: session.accepted.clone(),
        });
        let (stop, task) = session.start_with(&source, inbox);
        until("registration", || {
            session.book(&source).get(&session.sid).is_some()
        })
        .await;
        let address = session.book(&source).get(&session.sid).unwrap();
        Self {
            _root: root,
            fake,
            source,
            session,
            address,
            stop,
            task,
        }
    }

    /// Send a message and wait until the router has saved it `times` times.
    async fn send(&self, body: &str, times: usize) -> String {
        let id = self.fake.push(&self.address, body, "interrupt");
        self.saved(times).await;
        id
    }

    async fn saved(&self, times: usize) {
        until("the message to be saved", || {
            self.session.accepted.load(Ordering::SeqCst) >= times
        })
        .await;
    }

    fn change(&self, id: &str, change: impl FnOnce(&mut Value)) {
        let store = self.session.store.lock().unwrap();
        let id = format!("{INPUT_PREFIX}{id}");
        let (revision, mut input) = store
            .session_input(&self.session.sid, &id)
            .unwrap()
            .unwrap();
        change(&mut input);
        store
            .save_session_input(&self.session.sid, &id, revision, &input)
            .unwrap();
    }

    fn read(&self, id: &str) {
        self.change(id, |input| input["acknowledged_at_ms"] = json!(1));
    }

    fn acks(&self) -> usize {
        self.fake.calls("ack_agent_message").len() + self.fake.state.lock().unwrap().stream_acks
    }

    async fn end(self) -> (Fake, Vec<(String, Value)>) {
        self.stop.send(true).unwrap();
        self.task.await.unwrap();
        (self.fake, self.session.inputs())
    }
}

#[tokio::test]
async fn a_held_message_stays_one_input_over_a_reconnect_and_is_acknowledged_once() {
    let job = Job::start(false).await;
    until("stream", || job.fake.opens() == 1).await;
    let id = job.send("please rebase", 1).await;
    job.fake.kill_streams(0);
    until("reconnect", || job.fake.opens() >= 2).await;
    job.saved(2).await;
    assert_eq!((job.fake.status(&id).as_str(), job.acks()), ("queued", 0));

    job.read(&id);
    until("acknowledgement", || job.fake.status(&id) == "accepted").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(job.acks(), 1);
    let (_, inputs) = job.end().await;
    assert_eq!(inputs.len(), 1);
    assert!(inputs[0].1.get("withdrawn").is_none());
}

#[tokio::test]
async fn a_held_message_is_polled_again_without_a_second_input_or_acknowledgement() {
    let job = Job::start(true).await;
    let id = job.send("please rebase", 3).await;
    assert_eq!((job.fake.status(&id).as_str(), job.acks()), ("queued", 0));

    job.read(&id);
    until("acknowledgement", || job.fake.status(&id) == "accepted").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(job.acks(), 1);
    assert_eq!(job.end().await.1.len(), 1);
}

#[tokio::test]
async fn a_message_withdrawn_by_a_person_is_rejected_with_the_reason() {
    let job = Job::start(false).await;
    let id = job.send("please rebase", 1).await;
    job.change(&id, |input| {
        input["withdrawn"] = json!({"at_ms": 1, "reason": "sent in error"});
    });
    until("acknowledgement", || job.fake.status(&id) == "rejected").await;
    assert_eq!(
        job.fake.calls("ack_agent_message")[0]["reason"],
        "sent in error"
    );
    job.end().await;
}

#[tokio::test]
async fn ending_acknowledges_what_was_read_before_it_closes_and_withdraws_the_rest() {
    let job = Job::start(false).await;
    let read = job.send("read at the last moment", 1).await;
    let unread = job.send("never read", 2).await;
    // Held by the store lock, the link cannot see the read before the stop.
    {
        let store = job.session.store.clone();
        let id = format!("{INPUT_PREFIX}{read}");
        let store = store.lock().unwrap();
        let (revision, mut input) = store.session_input(&job.session.sid, &id).unwrap().unwrap();
        input["acknowledged_at_ms"] = json!(1);
        store
            .save_session_input(&job.session.sid, &id, revision, &input)
            .unwrap();
        job.stop.send(true).unwrap();
    }
    let sid = job.session.sid.clone();
    let store = job.session.store.clone();
    let (fake, inputs) = job.end().await;
    assert_eq!(fake.status(&read), "accepted");
    assert_eq!(fake.status(&unread), "queued", "Source expires it");
    let calls: Vec<String> = fake
        .state
        .lock()
        .unwrap()
        .calls
        .iter()
        .map(|(tool, _)| tool.clone())
        .collect();
    assert_eq!(calls.last().unwrap(), "close_agent_session");
    let withdrawn: Vec<bool> = inputs
        .iter()
        .map(|(_, input)| input.get("withdrawn").is_some())
        .collect();
    assert_eq!(withdrawn, [false, true]);
    // Delivered again to a resumed session, it is still neither read nor rejected.
    assert_eq!(read_outcome(&store.lock().unwrap(), &sid, &unread), None);
}

#[tokio::test]
async fn a_lapsed_registration_withdraws_what_source_expired() {
    let job = Job::start(false).await;
    until("stream", || job.fake.opens() == 1).await;
    let id = job.send("please rebase", 1).await;
    {
        let mut state = job.fake.state.lock().unwrap();
        state.sessions.get_mut(&job.address).unwrap().live = false;
        for message in &mut state.messages {
            message.status = "expired".into();
        }
    }
    until("the same address again", || {
        job.fake.calls("register_agent_session").len() == 2
    })
    .await;
    assert_eq!(job.fake.status(&id), "expired");
    let (fake, inputs) = job.end().await;
    assert!(inputs[0].1.get("withdrawn").is_some());
    assert!(fake.calls("ack_agent_message").is_empty());
}

#[tokio::test]
async fn one_failed_acknowledgement_does_not_cost_the_other_read_messages_theirs() {
    let job = Job::start(false).await;
    let failing = job.send("the first", 1).await;
    let others = [
        job.send("the second", 2).await,
        job.send("the third", 3).await,
    ];
    job.fake.state.lock().unwrap().fail_ack = Some(failing.clone());
    {
        // The link cannot settle before the stop while the store is locked.
        let store = job.session.store.clone();
        let store = store.lock().unwrap();
        for message in [&failing, &others[0], &others[1]] {
            let id = format!("{INPUT_PREFIX}{message}");
            let (revision, mut input) =
                store.session_input(&job.session.sid, &id).unwrap().unwrap();
            input["acknowledged_at_ms"] = json!(1);
            store
                .save_session_input(&job.session.sid, &id, revision, &input)
                .unwrap();
        }
        job.stop.send(true).unwrap();
    }
    let (fake, _) = job.end().await;
    assert_eq!(fake.status(&failing), "queued");
    for id in &others {
        assert_eq!(fake.status(id), "accepted");
    }
}

/// `shutdown` allows as long as `Timing::close` for everything a link does.
#[tokio::test]
async fn a_hung_acknowledgement_leaves_time_to_close_the_registration() {
    let job = Job::start(false).await;
    let id = job.send("please rebase", 1).await;
    job.fake.state.lock().unwrap().hang_acks = Some(0);
    job.read(&id);
    until("the acknowledgement to hang", || {
        job.fake.state.lock().unwrap().hang_acks > Some(0)
    })
    .await;
    job.stop.send(true).unwrap();
    let ended = tokio::time::timeout(fast().close, job.task).await;
    assert_eq!(job.fake.calls("close_agent_session").len(), 1);
    ended.unwrap().unwrap();
}

/// The job's close was lost, so Source still has the message queued.
#[tokio::test]
async fn an_ordinary_resume_rejects_a_message_the_one_turn_run_withdrew() {
    let job = Job::start(false).await;
    let id = job.send("please rebase", 1).await;
    job.stop.send(true).unwrap();
    job.task.await.unwrap();
    assert_eq!(job.fake.status(&id), "queued");

    let (stop, task) = job.session.start(&job.source);
    until("an outcome", || job.fake.status(&id) != "queued").await;
    assert_eq!(job.fake.status(&id), "rejected");
    assert_eq!(job.session.inputs().len(), 1);
    stop.send(true).unwrap();
    task.await.unwrap();
}
