mod fixture;

use std::io::{self, Write};

use protocol::{FrameKind, ListSessionsPayload, SessionListPayload};
use tokio::sync::oneshot;

struct PausedFile {
    file: std::fs::File,
    entered: Option<oneshot::Sender<()>>,
    release: std::sync::mpsc::Receiver<()>,
    resumed: Option<oneshot::Sender<()>>,
}

impl Write for PausedFile {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if let Some(entered) = self.entered.take() {
            entered.send(()).expect("observe blocked diagnostics");
            let _ = self.release.recv();
        }
        self.file.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()?;
        if let Some(resumed) = self.resumed.take() {
            let _ = resumed.send(());
        }
        Ok(())
    }
}

async fn expect_list(client: &mut client::Connection, limit: u32) {
    client
        .list_sessions(ListSessionsPayload {
            limit: Some(limit),
            ..Default::default()
        })
        .await
        .expect("request session list");
    let response = fixture::next_frame_matching_on(
        client,
        "session list during diagnostic backpressure",
        |frame| matches!(frame.kind, FrameKind::SessionList | FrameKind::CommandError),
    )
    .await;
    let page: SessionListPayload = response.parse_payload().expect("valid session list");
    assert_eq!(page.page.limit, Some(limit));
}

#[test]
fn full_diagnostic_queue_does_not_stop_session_requests() {
    let (entered, blocked) = oneshot::channel();
    let (unblock, release) = std::sync::mpsc::channel();
    let (resumed, flushed) = oneshot::channel();
    let output = PausedFile {
        file: tempfile::tempfile().unwrap(),
        entered: Some(entered),
        release,
        resumed: Some(resumed),
    };
    let filter = tracing_subscriber::EnvFilter::new("off,server::session_transaction=info");
    server::host_diagnostics::run(output, 1, filter, move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                let mut fixture = fixture::Fixture::new().await;
                blocked.await.expect("bootstrap reached diagnostic output");
                // At most one more read can fit in the queue. Even the next
                // read must reach this client before the disk recovers.
                expect_list(&mut fixture.client, 1).await;
                expect_list(&mut fixture.client, 2).await;
                unblock.send(()).expect("resume diagnostic output");
                flushed.await.expect("disk resumed");
                expect_list(&mut fixture.client, 3).await;
                Ok(())
            })
    })
    .expect("run host with production diagnostics");
}
