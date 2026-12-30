// Copyright 2026 The NativeLink Authors. All rights reserved.
//
// Licensed under the Functional Source License, Version 1.1, Apache 2.0 Future License (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//    See LICENSE file for details
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Tests for `ConnectionManager`'s permit accounting.
//!
//! The bug these tests exist to prevent: in production we observed
//! `available_connections: 18446744073709551589` (`u64::MAX − 26`) while
//! `waiting_connections` climbed unbounded, ultimately killing the worker
//! process via `OOMKilled` (exit 137). Switching from a manual `usize`
//! counter to `Arc<Semaphore>` with `OwnedSemaphorePermit` makes the leak
//! structurally impossible — these tests pin that property by exercising
//! the full request-acquire-release cycle through the public API many
//! times over a tight permit budget. With a leak, the cycle eventually
//! blocks forever; without one, every iteration completes inside the
//! per-call timeout.

use core::pin::Pin;
use core::sync::atomic::{AtomicUsize, Ordering};
use core::time::Duration;
use std::sync::Arc;

use futures::StreamExt;

use nativelink_config::stores::{GrpcEndpoint, Retry};
use nativelink_error::Error;
use nativelink_macro::nativelink_test;
use nativelink_proto::google::bytestream::byte_stream_client::ByteStreamClient;
use nativelink_proto::google::bytestream::byte_stream_server::{ByteStream, ByteStreamServer};
use nativelink_proto::google::bytestream::{
    QueryWriteStatusRequest, QueryWriteStatusResponse, ReadRequest, ReadResponse, WriteRequest,
    WriteResponse,
};
use nativelink_util::background_spawn;
use nativelink_util::connection_manager::{Connection, ConnectionManager};
use nativelink_util::tls_utils::load_balanced_options;
use pretty_assertions::assert_eq;
use tokio::io::copy_bidirectional;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::time::timeout;
use tokio_stream::Stream;
use tonic::transport::server::TcpIncoming;
use tonic::transport::{Endpoint, Server};
use tonic::{Code, Request, Response, Status, Streaming};

#[derive(Clone)]
struct FakeByteStream;

#[tonic::async_trait]
impl ByteStream for FakeByteStream {
    type ReadStream = Pin<Box<dyn Stream<Item = Result<ReadResponse, Status>> + Send + 'static>>;

    async fn read(
        &self,
        _request: Request<ReadRequest>,
    ) -> Result<Response<Self::ReadStream>, Status> {
        Err(Status::unimplemented("fake"))
    }

    async fn write(
        &self,
        _request: Request<Streaming<WriteRequest>>,
    ) -> Result<Response<WriteResponse>, Status> {
        Err(Status::unimplemented("fake"))
    }

    async fn query_write_status(
        &self,
        _request: Request<QueryWriteStatusRequest>,
    ) -> Result<Response<QueryWriteStatusResponse>, Status> {
        Err(Status::unimplemented("fake"))
    }
}

async fn fake_grpc_server_endpoint() -> Endpoint {
    counting_grpc_server_endpoint().await.0
}

/// Like `fake_grpc_server_endpoint`, plus a count of accepted TCP connections.
async fn counting_grpc_server_endpoint() -> (Endpoint, Arc<AtomicUsize>) {
    let listener = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepted = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&accepted);
    let incoming = listener.inspect(move |_| {
        counter.fetch_add(1, Ordering::SeqCst);
    });
    background_spawn!("connection_manager_test_server", async move {
        Server::builder()
            .add_service(ByteStreamServer::new(FakeByteStream))
            .serve_with_incoming(incoming)
            .await
            .unwrap();
    });
    let endpoint = Endpoint::from_shared(format!("http://127.0.0.1:{port}")).unwrap();
    (endpoint, accepted)
}

/// The server accepts asynchronously from the client's connect, so poll.
async fn wait_for_accepted(accepted: &AtomicUsize, expected: usize) {
    timeout(Duration::from_secs(5), async {
        while accepted.load(Ordering::SeqCst) < expected {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("server did not accept connection #{expected} within 5s"));
}

fn balanced_config(endpoint: &Endpoint, max_connection_age_s: u64) -> GrpcEndpoint {
    GrpcEndpoint {
        address: format!("grpc://{}", endpoint.uri().authority().unwrap()),
        tls_config: None,
        concurrency_limit: None,
        connect_timeout_s: 30,
        tcp_keepalive_s: 0,
        http2_keepalive_interval_s: 0,
        http2_keepalive_timeout_s: 0,
        max_connection_age_s,
    }
}

/// Identity jitter so retry timing stays predictable in tests.
fn no_jitter() -> Arc<dyn Fn(Duration) -> Duration + Send + Sync> {
    Arc::new(|d| d)
}

#[nativelink_test]
async fn permits_released_on_drop_no_leak() -> Result<(), Error> {
    const MAX_CONCURRENT: usize = 2;
    const ITERATIONS: usize = 100;

    let endpoint = fake_grpc_server_endpoint().await;
    let cm = ConnectionManager::new(
        vec![(endpoint, None)],
        /* connections_per_endpoint = */ MAX_CONCURRENT,
        MAX_CONCURRENT,
        Retry::default(),
        no_jitter(),
    );

    for i in 0..ITERATIONS {
        let c1 = timeout(Duration::from_secs(5), cm.connection(format!("iter-{i}-a")))
            .await
            .unwrap_or_else(|_| panic!("iter {i}: first acquire blocked >5s — permit leak"))?;
        let c2 = timeout(Duration::from_secs(5), cm.connection(format!("iter-{i}-b")))
            .await
            .unwrap_or_else(|_| panic!("iter {i}: second acquire blocked >5s — permit leak"))?;
        drop(c1);
        drop(c2);
    }

    Ok(())
}

#[nativelink_test]
async fn aborted_caller_future_does_not_leak_permits() -> Result<(), Error> {
    const MAX_CONCURRENT: usize = 2;

    let endpoint = fake_grpc_server_endpoint().await;
    let cm = Arc::new(ConnectionManager::new(
        vec![(endpoint, None)],
        /* connections_per_endpoint = */ MAX_CONCURRENT,
        MAX_CONCURRENT,
        Retry::default(),
        no_jitter(),
    ));

    let mut handles = Vec::new();
    for i in 0..(MAX_CONCURRENT * 5) {
        let cm = Arc::clone(&cm);
        handles.push(tokio::spawn(async move {
            // Bind to `_conn` (not `_`) so the Connection lives until
            // task abort; bare `let _ = ...` would drop it immediately
            // and defeat the test.
            let _conn = cm.connection(format!("aborted-{i}")).await;
            futures::future::pending::<()>().await;
        }));
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    for h in handles {
        h.abort();
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let c1 = timeout(Duration::from_secs(5), cm.connection("post-abort-a".into()))
        .await
        .expect("post-abort acquire 1 blocked >5s — permit leak")?;
    let c2 = timeout(Duration::from_secs(5), cm.connection("post-abort-b".into()))
        .await
        .expect("post-abort acquire 2 blocked >5s — permit leak")?;
    drop(c1);
    drop(c2);
    Ok(())
}

#[nativelink_test]
async fn unbalanced_channel_establishes_connection() -> Result<(), Error> {
    const MAX_CONCURRENT: usize = 1;

    let endpoint = fake_grpc_server_endpoint().await;
    let cm = ConnectionManager::new(
        vec![(endpoint, None)],
        MAX_CONCURRENT,
        MAX_CONCURRENT,
        Retry::default(),
        no_jitter(),
    );

    // With `balanced_channel = false` the worker uses the direct
    // `Endpoint::connect` path; acquiring a connection within the timeout
    // proves that branch produces a usable channel.
    let conn = timeout(Duration::from_secs(5), cm.connection("unbalanced".into()))
        .await
        .expect("acquire blocked >5s — direct connect path did not produce a channel")?;
    drop(conn);
    Ok(())
}

#[nativelink_test]
async fn balanced_channel_establishes_connection() -> Result<(), Error> {
    const MAX_CONCURRENT: usize = 1;

    let endpoint = fake_grpc_server_endpoint().await;
    let options = load_balanced_options(&balanced_config(&endpoint, 0), Duration::ZERO)?;
    let cm = ConnectionManager::new(
        vec![(endpoint, Some(options))],
        MAX_CONCURRENT,
        MAX_CONCURRENT,
        Retry::default(),
        no_jitter(),
    );

    // With load-balancing options present the worker resolves the address
    // itself and dials one resolved backend; acquiring a connection within
    // the timeout proves that path produces a usable channel.
    let conn = timeout(Duration::from_secs(5), cm.connection("balanced".into()))
        .await
        .expect("acquire blocked >5s — load-balanced path did not produce a channel")?;
    drop(conn);
    Ok(())
}

#[nativelink_test]
async fn extra_request_above_max_blocks_until_a_release() -> Result<(), Error> {
    const MAX_CONCURRENT: usize = 2;

    let endpoint = fake_grpc_server_endpoint().await;
    let cm = Arc::new(ConnectionManager::new(
        vec![(endpoint, None)],
        MAX_CONCURRENT + 1,
        MAX_CONCURRENT,
        Retry::default(),
        no_jitter(),
    ));

    let c1 = cm.connection("hold-1".into()).await?;
    let c2 = cm.connection("hold-2".into()).await?;

    // Third request must be queued — racing it against a short timeout
    // proves it doesn't resolve while permits are exhausted.
    let cm_for_third = Arc::clone(&cm);
    let third = tokio::spawn(async move { cm_for_third.connection("queued-3".into()).await });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        third.is_finished(),
        false,
        "third connection resolved while permits were exhausted",
    );

    // Drop one held permit; the queued request should now resolve.
    drop(c1);
    let c3 = timeout(Duration::from_secs(5), third)
        .await
        .expect("queued request did not resolve within 5s of permit release")
        .unwrap()?;

    drop(c2);
    drop(c3);
    Ok(())
}

#[nativelink_test]
async fn balanced_channel_is_replaced_after_max_age() -> Result<(), Error> {
    let (endpoint, accepted) = counting_grpc_server_endpoint().await;
    let options = load_balanced_options(&balanced_config(&endpoint, 1), Duration::ZERO)?;
    let cm = ConnectionManager::new(
        vec![(endpoint, Some(options))],
        /* connections_per_endpoint = */ 1,
        /* max_concurrent_requests = */ 1,
        Retry::default(),
        no_jitter(),
    );

    drop(cm.connection("fresh".into()).await?);
    wait_for_accepted(&accepted, 1).await;

    // Past the 1s age plus the maximum +50% jitter. The pooled channel is
    // only retired when a request returns it, so use it once more.
    tokio::time::sleep(Duration::from_millis(1600)).await;
    drop(cm.connection("expired".into()).await?);

    let conn = timeout(Duration::from_secs(5), cm.connection("replacement".into()))
        .await
        .expect("acquire blocked >5s — expired channel was not replaced")?;
    wait_for_accepted(&accepted, 2).await;
    drop(conn);
    Ok(())
}

async fn call_reaches_backend(client: &mut ByteStreamClient<Connection>) -> bool {
    timeout(
        Duration::from_secs(5),
        client.query_write_status(QueryWriteStatusRequest::default()),
    )
    .await
    .expect("call blocked >5s")
    .is_err_and(|status| status.code() == Code::Unimplemented)
}

async fn closable_grpc_server_endpoint() -> (Endpoint, Arc<AtomicUsize>, watch::Sender<()>) {
    let backend = fake_grpc_server_endpoint().await;
    let backend_addr = backend.uri().authority().unwrap().to_string();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&accepted);
    let (close_all, closed) = watch::channel(());
    background_spawn!("connection_manager_test_closable_server", async move {
        loop {
            let (mut client, _) = listener.accept().await.unwrap();
            let mut backend = TcpStream::connect(&backend_addr).await.unwrap();
            let mut closed = closed.clone();
            closed.mark_unchanged();
            counter.fetch_add(1, Ordering::SeqCst);
            background_spawn!("connection_manager_test_closable_connection", async move {
                tokio::select! {
                    _ = copy_bidirectional(&mut client, &mut backend) => {}
                    _ = closed.changed() => {}
                }
            });
        }
    });
    let endpoint = Endpoint::from_shared(format!("http://{addr}")).unwrap();
    (endpoint, accepted, close_all)
}

#[nativelink_test]
async fn closed_balanced_connections_are_replaced_without_a_request() -> Result<(), Error> {
    const CONNECTIONS: usize = 4;

    let (endpoint, accepted, close_all) = closable_grpc_server_endpoint().await;
    let options = load_balanced_options(&balanced_config(&endpoint, 0), Duration::ZERO)?;
    let cm = ConnectionManager::new(
        vec![(endpoint, Some(options))],
        CONNECTIONS,
        CONNECTIONS,
        Retry::default(),
        no_jitter(),
    );
    wait_for_accepted(&accepted, CONNECTIONS).await;
    drop(cm.connection("established".into()).await?);

    close_all.send_replace(());

    wait_for_accepted(&accepted, 2 * CONNECTIONS).await;
    for i in 0..CONNECTIONS {
        let mut client = ByteStreamClient::new(cm.connection(format!("replaced-{i}")).await?);
        assert!(call_reaches_backend(&mut client).await);
    }
    assert_eq!(accepted.load(Ordering::SeqCst), 2 * CONNECTIONS);
    Ok(())
}

#[nativelink_test]
async fn lost_balanced_connection_does_not_redial() -> Result<(), Error> {
    let (endpoint, accepted, close_all) = closable_grpc_server_endpoint().await;
    let options = load_balanced_options(&balanced_config(&endpoint, 0), Duration::ZERO)?;
    let cm = ConnectionManager::new(
        vec![(endpoint, Some(options))],
        /* connections_per_endpoint = */ 1,
        /* max_concurrent_requests = */ 2,
        Retry::default(),
        no_jitter(),
    );
    let mut lost = ByteStreamClient::new(cm.connection("lost".into()).await?);
    assert!(call_reaches_backend(&mut lost).await);

    close_all.send_replace(());
    wait_for_accepted(&accepted, 2).await;

    for _ in 0..3 {
        assert!(!call_reaches_backend(&mut lost).await);
    }
    assert_eq!(accepted.load(Ordering::SeqCst), 2);
    let mut replacement = ByteStreamClient::new(cm.connection("replacement".into()).await?);
    assert!(call_reaches_backend(&mut replacement).await);
    Ok(())
}
