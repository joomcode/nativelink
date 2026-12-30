// Copyright 2024 The NativeLink Authors. All rights reserved.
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

use core::net::SocketAddr;
use core::pin::Pin;
use core::sync::atomic::{AtomicUsize, Ordering};
use core::task::{Context, Poll};
use core::time::Duration;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Instant;

use futures::Future;
use futures::future::BoxFuture;
use futures::stream::{FuturesUnordered, StreamExt, unfold};
use hyper::rt::{Read, ReadBufCursor, Write};
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioIo;
use nativelink_config::stores::Retry;
use nativelink_error::{Code, Error, make_err};
use opentelemetry::KeyValue;
use tokio::net::TcpStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tonic::codegen::http::Uri;
use tonic::codegen::{Service, StdError};
use tonic::transport::{Channel, Endpoint, channel};
use tracing::{debug, error, info, warn};

use crate::background_spawn;
use crate::metrics::CONNECTION_MANAGER_METRICS;
use crate::retry::{self, Retrier, RetryResult};
use crate::tls_utils::LoadBalancedOptions;

/// A helper utility that enables management of a suite of connections to an
/// upstream gRPC endpoint using Tonic.
#[derive(Debug)]
pub struct ConnectionManager {
    // The channel to request connections from the worker.
    worker_tx: mpsc::Sender<(String, oneshot::Sender<Connection>)>,
    /// Mirrors `ConnectionManagerWorker::metric_attrs` so the caller-side wait
    /// histogram carries the same endpoint label as the worker-side gauges.
    metric_attrs: Vec<KeyValue>,
}

/// The index into `ConnectionManagerWorker::endpoints`.
type EndpointIndex = usize;
/// The identifier for a given connection to a given Endpoint, used to identify
/// when a particular connection has failed or becomes available.
type ConnectionIndex = usize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ChannelIdentifier {
    /// The index into `ConnectionManagerWorker::endpoints` that established this
    /// Channel.
    endpoint_index: EndpointIndex,
    /// A unique identifier for this particular connection to the Endpoint.
    connection_index: ConnectionIndex,
}

/// The requests that can be made from a Connection to the
/// `ConnectionManagerWorker` such as informing it that it's been dropped or that
/// an error occurred.
enum ConnectionRequest {
    /// Notify that a Connection was dropped, if it was dropped while the
    /// connection was still pending, then return the pending Channel to be
    /// added back to the available channels.
    Dropped(Option<EstablishedChannel>),
    /// Notify that a Connection was established, return the Channel to the
    /// available channels.
    Connected(EstablishedChannel),
    /// Notify that there was a transport error on the given Channel, the bool
    /// specifies whether the connection was in the process of being established
    /// or not (i.e. whether it's been returned to available channels yet).
    Error((ChannelIdentifier, bool)),
}

/// The result of a Future that connects to a given Endpoint.  This is a tuple
/// of the index into the `ConnectionManagerWorker::endpoints` that this
/// connection is for, the iteration of the connection and the result of the
/// connection itself.
type IndexedChannel = Result<EstablishedChannel, (ChannelIdentifier, Error)>;

/// A channel that has been established to an endpoint with some metadata around
/// it to allow identification of the Channel if it errors in order to correctly
/// remove it.
#[derive(Debug, Clone)]
struct EstablishedChannel {
    /// The Channel itself that the meta data relates to.
    channel: Channel,
    /// The identifier of the channel in the worker.
    identifier: ChannelIdentifier,
    /// When set, the channel is replaced instead of being returned to the
    /// pool after this instant. See `GrpcEndpoint::max_connection_age_s`.
    expires_at: Option<Instant>,
}

/// The context of the worker used to manage all of the connections.  This
/// handles reconnecting to endpoints on errors and multiple connections to a
/// given endpoint.
struct ConnectionManagerWorker {
    /// The endpoints to establish Channels, the identifier of the last
    /// connection attempt to that endpoint, and the DNS-balancing settings to
    /// use if the store enabled load balancing for it.
    endpoints: Vec<(ConnectionIndex, Endpoint, Option<LoadBalancedOptions>)>,
    /// The channel used to communicate between a Connection and the worker.
    connection_tx: mpsc::UnboundedSender<ConnectionRequest>,
    /// Gates the maximum number of in-flight `Connection` objects.
    /// Was an explicit `usize` counter; now an `Arc<Semaphore>` so the
    /// `OwnedSemaphorePermit` held by each `Connection` releases on
    /// drop (RAII), instead of relying on a `ConnectionRequest::Dropped`
    /// round-trip that could be lost on tonic transport errors or task
    /// aborts.
    available_connections: Arc<Semaphore>,
    /// Channels that are currently being connected.
    connecting_channels: FuturesUnordered<Pin<Box<dyn Future<Output = IndexedChannel> + Send>>>,
    /// Connected channels that are available for use.
    available_channels: VecDeque<EstablishedChannel>,
    /// Requests for a Channel when available - (reason, request)
    waiting_connections: VecDeque<(String, oneshot::Sender<Connection>)>,
    /// The retry configuration for connecting to an Endpoint, on failure will
    /// restart the retrier after a 1 second delay.
    retrier: Retrier,
    /// Identifies this manager in the saturation metrics. Every `GrpcStore`
    /// builds its own manager, so this is what separates e.g. one fs-cas shard
    /// from another.
    metric_attrs: Vec<KeyValue>,
    /// Configured `max_concurrent_requests`, reported alongside the free count
    /// so a dashboard can show saturation without hard-coding the limit.
    permits_total: u64,
}

/// The maximum number of queued requests to obtain a connection from the
/// worker before applying back pressure to the requestor.  It makes sense to
/// keep this small since it has to wait for a response anyway.
const WORKER_BACKLOG: usize = 8;

impl ConnectionManager {
    /// Create a connection manager that creates a balance list between a given
    /// set of Endpoints.  This will restrict the number of concurrent requests
    /// and automatically re-connect upon transport error.
    pub fn new(
        endpoints: impl IntoIterator<Item = (Endpoint, Option<LoadBalancedOptions>)>,
        mut connections_per_endpoint: usize,
        mut max_concurrent_requests: usize,
        retry: Retry,
        jitter_fn: retry::JitterFn,
    ) -> Self {
        let (worker_tx, worker_rx) = mpsc::channel(WORKER_BACKLOG);
        // The connection messages always come from sync contexts (e.g. drop)
        // and therefore, we'd end up spawning for them if this was bounded
        // which defeats the object since there would be no backpressure
        // applied. Therefore it makes sense for this to be unbounded.
        let (connection_tx, connection_rx) = mpsc::unbounded_channel();
        let endpoints: Vec<_> = endpoints
            .into_iter()
            .map(|(endpoint, balanced_options)| (0, endpoint, balanced_options))
            .collect();
        // One label per manager. Endpoints of a single store share a manager,
        // so join them rather than emitting a series per endpoint.
        let endpoint_label = endpoints
            .iter()
            .map(|(_, endpoint, _)| endpoint.uri().to_string())
            .collect::<Vec<_>>()
            .join(",");
        let metric_attrs = vec![KeyValue::new("connection_manager_endpoint", endpoint_label)];
        let manager_attrs = metric_attrs.clone();
        let permits_total = max_concurrent_requests as u64;

        if max_concurrent_requests == 0 {
            max_concurrent_requests = Semaphore::MAX_PERMITS;
        } else {
            max_concurrent_requests = max_concurrent_requests.min(Semaphore::MAX_PERMITS);
        }
        if connections_per_endpoint == 0 {
            connections_per_endpoint = 1;
        }
        let worker = ConnectionManagerWorker {
            endpoints,
            available_connections: Arc::new(Semaphore::new(max_concurrent_requests)),
            connection_tx,
            connecting_channels: FuturesUnordered::new(),
            available_channels: VecDeque::new(),
            waiting_connections: VecDeque::new(),
            retrier: Retrier::new(
                Arc::new(|duration| Box::pin(tokio::time::sleep(duration))),
                jitter_fn,
                retry,
            ),
            metric_attrs,
            permits_total,
        };
        background_spawn!("connection_manager_worker_spawn", async move {
            worker
                .service_requests(connections_per_endpoint, worker_rx, connection_rx)
                .await;
        });
        Self {
            worker_tx,
            metric_attrs: manager_attrs,
        }
    }

    /// Get a Connection that can be used as a `tonic::Channel`, except it
    /// performs some additional counting to reconnect on error and restrict
    /// the number of concurrent connections.
    pub async fn connection(&self, reason: String) -> Result<Connection, Error> {
        let (tx, rx) = oneshot::channel();
        // There is no deadline on this wait, so the histogram is the only thing
        // that distinguishes "slow upstream" from "no permit will ever come".
        let started = Instant::now();
        self.worker_tx
            .send((reason, tx))
            .await
            .map_err(|err| make_err!(Code::Unavailable, "Requesting a new connection: {err:?}"))?;
        let result = rx
            .await
            .map_err(|err| make_err!(Code::Unavailable, "Waiting for a new connection: {err:?}"));
        CONNECTION_MANAGER_METRICS
            .permit_wait_duration
            .record(started.elapsed().as_secs_f64() * 1000.0, &self.metric_attrs);
        result
    }
}

impl ConnectionManagerWorker {
    async fn service_requests(
        mut self,
        connections_per_endpoint: usize,
        mut worker_rx: mpsc::Receiver<(String, oneshot::Sender<Connection>)>,
        mut connection_rx: mpsc::UnboundedReceiver<ConnectionRequest>,
    ) {
        // Make the initial set of connections, connection failures will be
        // handled in the same way as future transport failures, so no need to
        // do anything special.
        for endpoint_index in 0..self.endpoints.len() {
            for _ in 0..connections_per_endpoint {
                self.connect_endpoint(endpoint_index, None);
            }
        }

        // The main worker loop, when select resolves one of its arms the other
        // ones are cancelled, therefore it's important that they maintain no
        // state while `await`-ing.  This is enforced through the use of
        // non-async functions to do all of the work.
        loop {
            tokio::select! {
                request = worker_rx.recv() => {
                    let Some((reason, request)) = request else {
                        // The ConnectionManager was dropped, shut down the
                        // worker.
                        break;
                    };
                    self.handle_worker(reason, request);
                }
                maybe_request = connection_rx.recv() => {
                    if let Some(request) = maybe_request {
                        self.handle_connection(request);
                    }
                }
                maybe_connection_result = self.connect_next() => {
                    if let Some(connection_result) = maybe_connection_result {
                        self.handle_connected(connection_result);
                    }
                }
            }
        }
    }

    async fn connect_next(&mut self) -> Option<IndexedChannel> {
        if self.connecting_channels.is_empty() {
            // Make this Future never resolve, we will get cancelled by the
            // select if there's some change in state to `self` and can re-enter
            // and evaluate `connecting_channels` again.
            futures::future::pending::<()>().await;
        }
        self.connecting_channels.next().await
    }

    // This must never be made async otherwise the select may cancel it.
    fn handle_connected(&mut self, connection_result: IndexedChannel) {
        match connection_result {
            Ok(established_channel) => {
                self.available_channels.push_back(established_channel);
                self.maybe_available_connection();
            }
            // When the retrier runs out of attempts start again from the
            // beginning of the retry period.  Never want to be in a
            // situation where we give up on an Endpoint forever.
            Err((identifier, _)) => {
                self.connect_endpoint(identifier.endpoint_index, Some(identifier.connection_index));
            }
        }
    }

    fn connect_endpoint(&mut self, endpoint_index: usize, connection_index: Option<usize>) {
        let Some((current_connection_index, endpoint, balanced_options)) =
            self.endpoints.get_mut(endpoint_index)
        else {
            // Unknown endpoint, this should never happen.
            error!(?endpoint_index, "Connection to unknown endpoint requested");
            return;
        };
        let is_backoff = connection_index.is_some();
        let connection_index = connection_index.unwrap_or_else(|| {
            *current_connection_index += 1;
            *current_connection_index
        });
        if is_backoff {
            warn!(
                ?connection_index,
                endpoint = ?endpoint.uri(),
                "Connection failed, reconnecting"
            );
        } else {
            info!(
                ?connection_index,
                endpoint = ?endpoint.uri(),
                "Creating new connection"
            );
        }
        let identifier = ChannelIdentifier {
            endpoint_index,
            connection_index,
        };
        let max_age = balanced_options
            .as_ref()
            .map(LoadBalancedOptions::max_connection_age)
            .filter(|age| !age.is_zero());
        let balanced_options = balanced_options.clone();
        let connection_tx = self.connection_tx.clone();
        let connection_stream = unfold(endpoint.clone(), move |endpoint| {
            let balanced_options = balanced_options.clone();
            let closed = NotifyClosed {
                tx: connection_tx.clone(),
                identifier,
            };
            async move {
                match balanced_options {
                    Some(options) => Self::load_balanced_channel(endpoint, &options, closed).await,
                    None => Self::channel(endpoint).await,
                }
            }
        });
        let retrier = self.retrier.clone();
        self.connecting_channels.push(Box::pin(async move {
            if is_backoff {
                // Just in case the retry config is 0, then we need to
                // introduce some delay so we aren't in a hard loop.
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            retrier.retry(connection_stream).await.map_or_else(
                |err| Err((identifier, err)),
                |channel| {
                    Ok(EstablishedChannel {
                        channel: channel.into(),
                        identifier,
                        // Jitter so a pool dialed at once does not expire at once.
                        expires_at: max_age.map(|age| {
                            Instant::now() + age.mul_f64(1.0 + rand::random_range(0.0..0.5))
                        }),
                    })
                },
            )
        }));
    }

    async fn channel(endpoint: Endpoint) -> Option<(RetryResult<Channel>, Endpoint)> {
        Some((
            endpoint
                .connect()
                .await
                .map_err(|err| {
                    make_err!(
                        Code::Unavailable,
                        "Failed to connect to {:?}: {err:?}",
                        endpoint.uri()
                    )
                })
                .map_or_else(RetryResult::Retry, RetryResult::Ok),
            endpoint,
        ))
    }

    /// Establish one connection of a load-balanced target.
    ///
    /// Re-resolves DNS on every attempt and dials one resolved address,
    /// round-robining across them so the pooled connections spread over the
    /// available backends. The resulting channel is a regular tonic channel
    /// built from the full endpoint configuration, so HTTP/2 keepalive
    /// detects a silently dead peer and the resulting transport error makes
    /// the manager replace the connection — which resolves DNS again and
    /// lands on a live backend.
    ///
    /// This used to build a ginepro `LoadBalancedChannel`, which has no
    /// keepalive setter. A backend that vanished without closing its
    /// connections (e.g. a scaled-in pod) then wedged every RPC routed to
    /// it for `rpc_timeout_s` (or forever when disabled), pinning
    /// concurrency permits until the whole store stalled.
    async fn load_balanced_channel(
        endpoint: Endpoint,
        options: &LoadBalancedOptions,
        closed: NotifyClosed,
    ) -> Option<(RetryResult<Channel>, Endpoint)> {
        /// Spreads connection attempts across resolved addresses. Global on
        /// purpose: it only needs to keep the pool from dialing the same
        /// address every time, not provide per-target fairness.
        static NEXT_ADDR: AtomicUsize = AtomicUsize::new(0);

        let uri = endpoint.uri().clone();
        // Validated in `tls_utils::load_balanced_options`.
        let (Some(host), Some(port)) = (uri.host(), uri.port_u16()) else {
            return Some((
                RetryResult::Err(make_err!(
                    Code::InvalidArgument,
                    "Unable to get host and port from endpoint {uri}"
                )),
                endpoint,
            ));
        };

        let addrs = match tokio::time::timeout(
            options.connect_timeout(),
            tokio::net::lookup_host((host, port)),
        )
        .await
        {
            Err(_elapsed) => {
                return Some((
                    RetryResult::Retry(make_err!(
                        Code::Unavailable,
                        "DNS resolution of {host}:{port} timed out"
                    )),
                    endpoint,
                ));
            }
            Ok(Err(err)) => {
                return Some((
                    RetryResult::Retry(make_err!(
                        Code::Unavailable,
                        "DNS resolution of {host}:{port} failed: {err:?}"
                    )),
                    endpoint,
                ));
            }
            Ok(Ok(addrs)) => {
                let addrs: Vec<SocketAddr> = addrs.collect();
                if addrs.is_empty() {
                    return Some((
                        RetryResult::Retry(make_err!(
                            Code::Unavailable,
                            "DNS resolution of {host}:{port} returned no addresses"
                        )),
                        endpoint,
                    ));
                }
                addrs
            }
        };
        let addr = addrs[NEXT_ADDR.fetch_add(1, Ordering::Relaxed) % addrs.len()];

        let per_addr_endpoint = match crate::tls_utils::balanced_endpoint(options, addr) {
            Ok(per_addr_endpoint) => per_addr_endpoint,
            Err(err) => return Some((RetryResult::Err(err), endpoint)),
        };

        Some((
            per_addr_endpoint
                .connect_with_connector(DialOnce::new(&per_addr_endpoint, closed))
                .await
                .map_err(|err| {
                    make_err!(
                        Code::Unavailable,
                        "Failed to connect to {addr} (resolved from {uri}): {err:?}"
                    )
                })
                .map_or_else(RetryResult::Retry, RetryResult::Ok),
            endpoint,
        ))
    }

    /// Publish gate saturation. Called after every state change, so a wedged
    /// manager is visible as `permits_available == 0` with `waiting_requests`
    /// pinned above zero, which no other metric shows.
    fn record_saturation(&self) {
        let metrics = &*CONNECTION_MANAGER_METRICS;
        metrics
            .permits_total
            .record(self.permits_total, &self.metric_attrs);
        metrics.permits_available.record(
            self.available_connections.available_permits() as u64,
            &self.metric_attrs,
        );
        metrics
            .waiting_requests
            .record(self.waiting_connections.len() as u64, &self.metric_attrs);
    }

    // This must never be made async otherwise the select may cancel it.
    fn handle_worker(&mut self, reason: String, tx: oneshot::Sender<Connection>) {
        let maybe_permit = self.available_connections.clone().try_acquire_owned().ok();
        if let Some(permit) = maybe_permit
            && let Some(channel) = self.available_channels.pop_front()
        {
            debug!(reason, "ConnectionManager: request running");
            self.provide_channel(channel, tx, permit);
        } else {
            debug!(
                available_permits = self.available_connections.available_permits(),
                available_channels = self.available_channels.len(),
                waiting_connections = self.waiting_connections.len(),
                reason,
                "ConnectionManager: no connection available, request queued",
            );
            self.waiting_connections.push_back((reason, tx));
        }
        self.record_saturation();
    }

    fn provide_channel(
        &self,
        channel: EstablishedChannel,
        tx: oneshot::Sender<Connection>,
        permit: OwnedSemaphorePermit,
    ) {
        drop(tx.send(Connection {
            tx: self.connection_tx.clone(),
            pending_channel: Some(channel.channel.clone()),
            channel,
            _permit: permit,
        }));
    }

    fn maybe_available_connection(&mut self) {
        while !self.waiting_connections.is_empty() && !self.available_channels.is_empty() {
            let Some(permit) = self.available_connections.clone().try_acquire_owned().ok() else {
                break;
            };
            let Some(channel) = self.available_channels.pop_front() else {
                drop(permit);
                break;
            };
            let Some((reason, tx)) = self.waiting_connections.pop_front() else {
                self.available_channels.push_front(channel);
                drop(permit);
                break;
            };
            debug!(reason, "ConnectionManager: channel available, running");
            self.provide_channel(channel, tx, permit);
        }
        self.record_saturation();
    }

    // This must never be made async otherwise the select may cancel it.
    fn handle_connection(&mut self, request: ConnectionRequest) {
        match request {
            ConnectionRequest::Dropped(maybe_channel) => {
                if let Some(channel) = maybe_channel {
                    self.return_channel(channel);
                }
                self.maybe_available_connection();
            }
            ConnectionRequest::Connected(channel) => {
                self.return_channel(channel);
                self.maybe_available_connection();
            }
            // Handle a transport error on a connection by making it unavailable
            // for use and establishing a new connection to the endpoint.
            ConnectionRequest::Error((identifier, was_pending)) => {
                let should_reconnect = if was_pending {
                    true
                } else {
                    let original_length = self.available_channels.len();
                    self.available_channels
                        .retain(|channel| channel.identifier != identifier);
                    // Only reconnect if it wasn't already disconnected.
                    original_length != self.available_channels.len()
                };
                if should_reconnect {
                    self.connect_endpoint(identifier.endpoint_index, None);
                }
            }
        }
        self.record_saturation();
    }

    /// Put a channel back into the pool, or replace it if it is past its max
    /// age. A channel is outside the pool while a request holds it, so this
    /// is the single point where it can be retired without racing a user;
    /// requests still running on it keep their own clone and finish there.
    fn return_channel(&mut self, channel: EstablishedChannel) {
        if channel
            .expires_at
            .is_some_and(|expires_at| Instant::now() >= expires_at)
        {
            debug!(
                connection_index = channel.identifier.connection_index,
                "ConnectionManager: connection reached max age, replacing"
            );
            self.connect_endpoint(channel.identifier.endpoint_index, None);
        } else {
            self.available_channels.push_back(channel);
        }
    }
}

#[derive(Clone)]
struct NotifyClosed {
    tx: mpsc::UnboundedSender<ConnectionRequest>,
    identifier: ChannelIdentifier,
}

struct DialOnce {
    http: HttpConnector,
    closed: Option<NotifyClosed>,
}

impl DialOnce {
    fn new(endpoint: &Endpoint, closed: NotifyClosed) -> Self {
        let mut http = HttpConnector::new();
        http.enforce_http(false);
        http.set_nodelay(endpoint.get_tcp_nodelay());
        http.set_keepalive(endpoint.get_tcp_keepalive());
        http.set_connect_timeout(endpoint.get_connect_timeout());
        Self {
            http,
            closed: Some(closed),
        }
    }
}

impl Service<Uri> for DialOnce {
    type Response = DialedIo;
    type Error = StdError;
    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.http.poll_ready(cx).map_err(Into::into)
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        let Some(closed) = self.closed.take() else {
            return Box::pin(async move { Err(format!("Connection to {uri} was lost").into()) });
        };
        let dial = self.http.call(uri);
        Box::pin(async move {
            Ok(DialedIo {
                io: dial.await?,
                closed,
            })
        })
    }
}

struct DialedIo {
    io: TokioIo<TcpStream>,
    closed: NotifyClosed,
}

impl Drop for DialedIo {
    fn drop(&mut self) {
        drop(
            self.closed
                .tx
                .send(ConnectionRequest::Error((self.closed.identifier, false))),
        );
    }
}

impl Read for DialedIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: ReadBufCursor<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl Write for DialedIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.io).poll_write_vectored(cx, bufs)
    }
}

/// An instance of this is obtained for every communication with the gGRPC
/// service.  This handles the permit for limiting concurrency, and also
/// re-connecting the underlying channel on error.  It depends on users
/// reporting all errors.
/// NOTE: This should never be cloneable because its lifetime is linked to the
///       semaphore permit it carries — `_permit` is released exactly once,
///       when the `Connection` drops.
#[derive(Debug)]
pub struct Connection {
    /// Communication with `ConnectionManagerWorker` to inform about transport
    /// errors and when the Connection is dropped.
    tx: mpsc::UnboundedSender<ConnectionRequest>,
    /// If set, the Channel that will be returned to the worker when connection
    /// completes (success or failure) or when the Connection is dropped if that
    /// happens before connection completes.
    pending_channel: Option<Channel>,
    /// The identifier to send to `tx`.
    channel: EstablishedChannel,
    _permit: OwnedSemaphorePermit,
}

impl Drop for Connection {
    fn drop(&mut self) {
        let pending_channel = self
            .pending_channel
            .take()
            .map(|channel| EstablishedChannel {
                channel,
                identifier: self.channel.identifier,
                expires_at: self.channel.expires_at,
            });
        drop(self.tx.send(ConnectionRequest::Dropped(pending_channel)));
    }
}

/// A wrapper around the `channel::ResponseFuture` that forwards errors to the `tx`.
pub struct ResponseFuture {
    /// The wrapped future that actually does the work.
    inner: channel::ResponseFuture,
    /// Communication with `ConnectionManagerWorker` to inform about transport
    /// errors.
    connection_tx: mpsc::UnboundedSender<ConnectionRequest>,
    /// The identifier to send to `connection_tx` on a transport error.
    identifier: ChannelIdentifier,
}

impl core::fmt::Debug for ResponseFuture {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ResponseFuture")
            .field("inner", &self.inner)
            .field("connection_tx", &self.connection_tx)
            .field("identifier", &self.identifier)
            .finish()
    }
}

/// This is mostly copied from `tonic::transport::channel` except it wraps it
/// to allow messaging about connection success and failure.
impl Service<tonic::codegen::http::Request<tonic::body::Body>> for Connection {
    type Response = tonic::codegen::http::Response<tonic::body::Body>;
    type Error = tonic::transport::Error;
    type Future = ResponseFuture;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        let result = self.channel.channel.poll_ready(cx);
        if let Poll::Ready(result) = &result {
            match result {
                Ok(()) => {
                    if let Some(pending_channel) = self.pending_channel.take() {
                        drop(
                            self.tx
                                .send(ConnectionRequest::Connected(EstablishedChannel {
                                    channel: pending_channel,
                                    identifier: self.channel.identifier,
                                    expires_at: self.channel.expires_at,
                                })),
                        );
                    }
                }
                Err(err) => {
                    debug!(?err, "Error while creating connection on channel");
                    drop(self.tx.send(ConnectionRequest::Error((
                        self.channel.identifier,
                        self.pending_channel.take().is_some(),
                    ))));
                }
            }
        }
        result
    }

    fn call(&mut self, request: tonic::codegen::http::Request<tonic::body::Body>) -> Self::Future {
        ResponseFuture {
            inner: self.channel.channel.call(request),
            connection_tx: self.tx.clone(),
            identifier: self.channel.identifier,
        }
    }
}

/// This is mostly copied from `tonic::transport::channel` except it wraps it
/// to allow messaging about connection failure.
impl Future for ResponseFuture {
    type Output =
        Result<tonic::codegen::http::Response<tonic::body::Body>, tonic::transport::Error>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let result = Pin::new(&mut self.inner).poll(cx);
        if let Poll::Ready(Err(_)) = &result {
            drop(
                self.connection_tx
                    .send(ConnectionRequest::Error((self.identifier, false))),
            );
        }
        result
    }
}
