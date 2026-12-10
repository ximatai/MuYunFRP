//! WSS layout experiment. See transport-comparison.md for the run and scope.

use std::sync::Arc;

use rcgen::CertifiedKey;
use socket2::SockRef;
use tokio::task::AbortHandle;
use tokio_rustls::rustls::pki_types::{PrivatePkcs8KeyDer, ServerName};
use tokio_rustls::rustls::{ClientConfig, RootCertStore, ServerConfig, version};
use tokio_rustls::{TlsAcceptor, TlsConnector, TlsStream};

use super::*;

const SHORT_BYTES: usize = 1024;
const SLOW_BYTES: usize = 128 * 1024 + 37;
const SAMPLES: usize = 200;
const WARMUP_ROUNDS: usize = 10;
const LOCAL_TAIL_BUDGET: Duration = Duration::from_millis(10);

pub(super) type Wss = WebSocketStream<TlsStream<TcpStream>>;

pub(super) struct TlsLab {
    client: TlsConnector,
    server: TlsAcceptor,
}

#[derive(Clone, Copy, Debug)]
struct SocketBuffers {
    send: usize,
    receive: usize,
}

impl SocketBuffers {
    fn read(tcp: &TcpStream) -> io::Result<Self> {
        let socket = SockRef::from(tcp);
        Ok(Self {
            send: socket.send_buffer_size()?,
            receive: socket.recv_buffer_size()?,
        })
    }
}

struct OpenCost {
    tcp: Duration,
    tls: Duration,
    upgrade: Duration,
}

impl OpenCost {
    fn total(&self) -> Duration {
        self.tcp + self.tls + self.upgrade
    }
}

impl TlsLab {
    pub(super) fn new() -> Result<Self> {
        let CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec!["localhost".to_owned()])?;
        let key = PrivatePkcs8KeyDer::from(signing_key.serialize_der());
        let mut roots = RootCertStore::empty();
        roots.add(cert.der().clone())?;
        let mut client = ClientConfig::builder_with_protocol_versions(&[&version::TLS13])
            .with_root_certificates(roots)
            .with_no_client_auth();
        client.resumption = tokio_rustls::rustls::client::Resumption::disabled();
        let mut server = ServerConfig::builder_with_protocol_versions(&[&version::TLS13])
            .with_no_client_auth()
            .with_single_cert(vec![cert.der().clone()], key.into())?;
        server.send_tls13_tickets = 0;
        Ok(Self {
            client: TlsConnector::from(Arc::new(client)),
            server: TlsAcceptor::from(Arc::new(server)),
        })
    }

    pub(super) async fn pair(&self) -> Result<[Wss; ENDPOINTS]> {
        let (ws, _, _) = self.connect().await?;
        Ok(ws)
    }

    async fn connect(&self) -> Result<([Wss; ENDPOINTS], OpenCost, [SocketBuffers; ENDPOINTS])> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let address = listener.local_addr()?;
        let started = Instant::now();
        let (client, (server, _)) =
            tokio::try_join!(TcpStream::connect(address), listener.accept())?;
        client.set_nodelay(true)?;
        server.set_nodelay(true)?;
        let tcp = started.elapsed();
        let buffers = [SocketBuffers::read(&client)?, SocketBuffers::read(&server)?];

        let started = Instant::now();
        let (client, server) = tokio::try_join!(
            self.client
                .connect(ServerName::try_from("localhost")?, client),
            self.server.accept(server),
        )?;
        let tls = started.elapsed();

        let started = Instant::now();
        let config = ws_config();
        let ((client, _), server) = tokio::try_join!(
            client_async_with_config(
                format!("wss://localhost:{}/", address.port()),
                TlsStream::from(client),
                Some(config),
            ),
            accept_async_with_config(TlsStream::from(server), Some(config)),
        )?;
        let upgrade = started.elapsed();
        Ok(([client, server], OpenCost { tcp, tls, upgrade }, buffers))
    }
}

struct Connection {
    tasks: JoinSet<Result>,
    close: [oneshot::Sender<()>; ENDPOINTS],
    abort_client: AbortHandle,
}

impl Connection {
    fn start(
        [client, server]: [Wss; ENDPOINTS],
        [left, right]: [[Option<Flow>; STREAMS]; ENDPOINTS],
        stats: &watch::Sender<Backlog>,
    ) -> Self {
        let mut tasks = JoinSet::new();
        let (close_client, stop_client) = oneshot::channel();
        let (close_server, stop_server) = oneshot::channel();
        let abort_client = tasks.spawn(relay(client, left, stats.clone(), 0, stop_client));
        tasks.spawn(relay(server, right, stats.clone(), 1, stop_server));
        Self {
            tasks,
            close: [close_client, close_server],
            abort_client,
        }
    }

    async fn close(self) -> Result {
        let Self {
            mut tasks,
            close: [client, server],
            ..
        } = self;
        client
            .send(())
            .map_err(|()| "WSS client exited before Close")?;
        while let Some(result) = tasks.join_next().await {
            result??;
        }
        drop(server);
        Ok(())
    }

    async fn sever(mut self) -> Result {
        // Dropping one endpoint's transport closes its TCP socket without
        // sending WebSocket Close or TLS close_notify. The other endpoint
        // must discover the failure through its reader.
        self.abort_client.abort();
        let mut cancelled = 0;
        let mut peer_errors = 0;
        while let Some(result) = self.tasks.join_next().await {
            match result {
                Err(error) if error.is_cancelled() => cancelled += 1,
                Ok(Err(error)) => {
                    let Some(ws_error) =
                        error.downcast_ref::<tokio_tungstenite::tungstenite::Error>()
                    else {
                        return Err(error);
                    };
                    use tokio_tungstenite::tungstenite::{Error, error::ProtocolError};
                    assert!(
                        matches!(ws_error, Error::Io(error) if matches!(
                            error.kind(), ErrorKind::UnexpectedEof | ErrorKind::ConnectionReset
                        )) || matches!(
                            ws_error,
                            Error::Protocol(ProtocolError::ResetWithoutClosingHandshake)
                        ),
                        "unexpected WSS peer error: {ws_error}"
                    );
                    peer_errors += 1;
                }
                other => panic!("expected an abrupt WSS disconnect, got {other:?}"),
            }
        }
        assert_eq!((cancelled, peer_errors), (1, 1));
        Ok(())
    }
}

struct FlowPeers {
    source: TcpStream,
    target: TcpStream,
}

async fn wired_flow(
    source: usize,
    gate: Option<WriteGate>,
) -> Result<(FlowPeers, [Option<Flow>; ENDPOINTS])> {
    let ((source_peer, relay_source), (relay_target, target_peer)) =
        tokio::try_join!(tcp_pair(), tcp_pair())?;
    let mut flows = [
        Some(Flow {
            tcp: relay_source,
            gate: None,
        }),
        Some(Flow {
            tcp: relay_target,
            gate,
        }),
    ];
    flows.swap(0, source);
    Ok((
        FlowPeers {
            source: source_peer,
            target: target_peer,
        },
        flows,
    ))
}

fn bindings(
    [slow_left, slow_right]: [Option<Flow>; ENDPOINTS],
    [fast_left, fast_right]: [Option<Flow>; ENDPOINTS],
) -> [[Option<Flow>; STREAMS]; ENDPOINTS] {
    [[slow_left, fast_left], [slow_right, fast_right]]
}

fn full_window(stats: &Backlog, direction: usize, stream: usize) -> bool {
    stats.frames[direction][stream] == WINDOW_FRAMES
        && stats.received_frames[direction][stream] == WINDOW_FRAMES
}

async fn wait_for_window(
    entered: oneshot::Receiver<()>,
    stats: &mut watch::Receiver<Backlog>,
    direction: usize,
    stream: usize,
) -> Result<usize> {
    entered.await?;
    let full = stats
        .wait_for(|stats| full_window(stats, direction, stream))
        .await?;
    let bytes = full.bytes[direction][stream];
    assert!((1..=STREAM_BYTES).contains(&bytes));
    Ok(bytes)
}

async fn final_stats(stats: &mut watch::Receiver<Backlog>) -> Result<Backlog> {
    let stats = *stats.wait_for(|stats| stats.tunnel_bytes() == 0).await?;
    assert_eq!(stats.frames, [[0; STREAMS]; ENDPOINTS]);
    assert!(stats.peak_tunnel_bytes <= TUNNEL_BYTES);
    assert!(
        stats
            .peak_stream_bytes
            .iter()
            .flatten()
            .all(|&peak| peak <= STREAM_BYTES)
    );
    Ok(stats)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layout {
    Multiplexed,
    PerFlow,
}

#[derive(Clone, Copy, Debug)]
struct Case {
    layout: Layout,
    stalled: bool,
}

const CASES: [Case; 4] = [
    Case {
        layout: Layout::Multiplexed,
        stalled: false,
    },
    Case {
        layout: Layout::PerFlow,
        stalled: false,
    },
    Case {
        layout: Layout::Multiplexed,
        stalled: true,
    },
    Case {
        layout: Layout::PerFlow,
        stalled: true,
    },
];

struct Workload {
    fast_request: Vec<u8>,
    fast_response: Vec<u8>,
    slow_request: Vec<u8>,
    slow_response: Vec<u8>,
}

impl Workload {
    fn new() -> Self {
        Self {
            fast_request: payload(SHORT_BYTES, 43),
            fast_response: payload(SHORT_BYTES, 44),
            slow_request: payload(SLOW_BYTES, 17),
            slow_response: payload(80 * 1024 + 13, 18),
        }
    }
}

struct Sample {
    fast: Duration,
    primary_open: OpenCost,
    slow_open: Option<OpenCost>,
    fast_open: Option<OpenCost>,
    slow_recovery: Option<Duration>,
    slow_bytes: usize,
    peak_fast: usize,
    peak_slow: usize,
    peak_total: usize,
}

async fn sample(lab: &TlsLab, data: &Workload, case: Case, direction: usize) -> Result<Sample> {
    timeout(TEST_TIMEOUT, async {
        let (stats, mut snapshots) = watch::channel(Backlog::default());
        let (primary, primary_open, _) = lab.connect().await?;
        let (fast, fast_flow) = wired_flow(direction, None).await?;
        let (gate, entered, release) = write_gate();
        let (slow, slow_flow) = if case.stalled {
            let (slow, flow) = wired_flow(direction, Some(gate)).await?;
            (Some(slow), flow)
        } else {
            (None, [None, None])
        };

        let (main, control, slow_open, fast_flow) = match case.layout {
            Layout::Multiplexed => (
                Some(Connection::start(
                    primary,
                    bindings(slow_flow, fast_flow),
                    &stats,
                )),
                None,
                None,
                None,
            ),
            Layout::PerFlow => {
                let (main, cost) = if case.stalled {
                    let (ws, cost, _) = lab.connect().await?;
                    (
                        Some(Connection::start(
                            ws,
                            bindings(slow_flow, [None, None]),
                            &stats,
                        )),
                        Some(cost),
                    )
                } else {
                    (None, None)
                };
                (main, Some(primary), cost, Some(fast_flow))
            }
        };

        let mut slow = std::pin::pin!(async {
            match slow {
                Some(slow) => {
                    exchange_bytes(
                        slow.source,
                        slow.target,
                        &data.slow_request,
                        &data.slow_response,
                    )
                    .await
                }
                None => pending::<Result>().await,
            }
        });
        let slow_bytes = if case.stalled {
            tokio::select! {
                bytes = wait_for_window(entered, &mut snapshots, direction, 0) => bytes?,
                _ = &mut slow => return Err("slow flow ended before its write gate opened".into()),
            }
        } else {
            0
        };

        let (fast_connection, fast_open) = if let Some(fast_flow) = fast_flow {
            let (ws, cost, _) = lab.connect().await?;
            (
                Some(Connection::start(
                    ws,
                    bindings([None, None], fast_flow),
                    &stats,
                )),
                Some(cost),
            )
        } else {
            (None, None)
        };

        let started = Instant::now();
        exchange_bytes(
            fast.source,
            fast.target,
            &data.fast_request,
            &data.fast_response,
        )
        .await?;
        let fast = started.elapsed();

        let slow_recovery = if case.stalled {
            let after = *snapshots.borrow();
            assert!(full_window(&after, direction, 0));
            assert_eq!(after.bytes[direction][0], slow_bytes);
            let started = Instant::now();
            release
                .send(())
                .map_err(|()| "slow writer exited before release")?;
            slow.await?;
            Some(started.elapsed())
        } else {
            None
        };
        let done = final_stats(&mut snapshots).await?;
        for connection in [main, fast_connection].into_iter().flatten() {
            connection.close().await?;
        }
        drop(control);

        Ok(Sample {
            fast,
            primary_open,
            slow_open,
            fast_open,
            slow_recovery,
            slow_bytes,
            peak_fast: done.peak_stream_bytes[0][1].max(done.peak_stream_bytes[1][1]),
            peak_slow: done.peak_stream_bytes[0][0].max(done.peak_stream_bytes[1][0]),
            peak_total: done.peak_tunnel_bytes,
        })
    })
    .await?
}

async fn closed_without_data(mut peer: TcpStream) -> Result {
    match peer.read(&mut [0; 1]).await {
        Ok(0) => Ok(()),
        Err(error) if error.kind() == ErrorKind::ConnectionReset => Ok(()),
        other => Err(format!("expected TCP peer to close without data, got {other:?}").into()),
    }
}

async fn fault(lab: &TlsLab, layout: Layout) -> Result {
    timeout(TEST_TIMEOUT, async {
        let (stats, mut snapshots) = watch::channel(Backlog::default());
        let (primary, _, _) = lab.connect().await?;
        let (slow_gate, slow_entered, slow_release) = write_gate();
        let (fast_gate, fast_entered, fast_release) = write_gate();
        let (mut slow, slow_flow) = wired_flow(0, Some(slow_gate)).await?;
        let (mut fast, fast_flow) = wired_flow(1, Some(fast_gate)).await?;
        let (victim, survivor, control) = match layout {
            Layout::Multiplexed => (
                Connection::start(primary, bindings(slow_flow, fast_flow), &stats),
                None,
                None,
            ),
            Layout::PerFlow => {
                let (slow_ws, _, _) = lab.connect().await?;
                let (fast_ws, _, _) = lab.connect().await?;
                (
                    Connection::start(slow_ws, bindings(slow_flow, [None, None]), &stats),
                    Some(Connection::start(
                        fast_ws,
                        bindings([None, None], fast_flow),
                        &stats,
                    )),
                    Some(primary),
                )
            }
        };

        let slow_data = payload(STREAM_BYTES, 99);
        let fast_data = payload(STREAM_BYTES, 199);
        slow.source.write_all(&slow_data).await?;
        fast.source.write_all(&fast_data).await?;
        wait_for_window(slow_entered, &mut snapshots, 0, 0).await?;
        let fast_bytes = wait_for_window(fast_entered, &mut snapshots, 1, 1).await?;
        victim.sever().await?;

        tokio::try_join!(
            closed_without_data(slow.source),
            closed_without_data(slow.target)
        )?;
        let after = *snapshots.borrow();
        assert_eq!(after.bytes[0][0], 0);
        let closed = if let Some(survivor) = survivor {
            assert!(full_window(&after, 1, 1));
            assert_eq!(after.bytes[1][1], fast_bytes);
            fast_release
                .send(())
                .map_err(|()| "surviving fast writer exited")?;
            let response = payload(SHORT_BYTES, 201);
            let source = async {
                fast.source.shutdown().await?;
                let mut received = Vec::new();
                fast.source.read_to_end(&mut received).await?;
                assert_eq!(received, response);
                Ok::<(), io::Error>(())
            };
            let target = async {
                let mut received = Vec::new();
                fast.target.read_to_end(&mut received).await?;
                assert_eq!(received, fast_data);
                fast.target.write_all(&response).await?;
                fast.target.shutdown().await
            };
            tokio::try_join!(source, target)?;
            survivor.close().await?;
            1
        } else {
            tokio::try_join!(
                closed_without_data(fast.source),
                closed_without_data(fast.target)
            )?;
            2
        };

        drop(slow_release);
        drop(control);
        final_stats(&mut snapshots).await?;
        println!(
            "fault layout={layout:?} interrupted_flows={closed}/2 surviving_verified={}/2",
            2 - closed
        );
        Ok(())
    })
    .await?
}

fn tails(mut values: Vec<Duration>) -> String {
    if values.is_empty() {
        return "n/a".to_owned();
    }
    values.sort_unstable();
    let at =
        |percent: usize| values[(percent * values.len()).div_ceil(100) - 1].as_secs_f64() * 1000.0;
    format!("{:.3}/{:.3}/{:.3}", at(50), at(95), at(99))
}

fn report(case: Case, samples: &[Sample]) {
    let collect = |select: fn(&Sample) -> Duration| tails(samples.iter().map(select).collect());
    let optional = |select: fn(&Sample) -> Option<Duration>| {
        tails(samples.iter().filter_map(select).collect())
    };
    let max = |select: fn(&Sample) -> usize| samples.iter().map(select).max().unwrap_or(0);
    let slow_min = samples.iter().map(|s| s.slow_bytes).min().unwrap_or(0);
    let short_over_budget = samples
        .iter()
        .filter(|s| s.fast > LOCAL_TAIL_BUDGET)
        .count();
    let wss_connections = match case.layout {
        Layout::Multiplexed => 1,
        Layout::PerFlow => 2 + usize::from(case.stalled),
    };

    println!(
        "layout={:?} slow_stalled={} completion={}/{} peak_active_wss={wss_connections} short_over_{:?}={short_over_budget}",
        case.layout,
        case.stalled,
        samples.len(),
        SAMPLES,
        LOCAL_TAIL_BUDGET,
    );
    println!("  warm_short_ms={}", collect(|s| s.fast));
    println!(
        "  primary_open_ms={} (tcp={} tls={} upgrade={})",
        collect(|s| s.primary_open.total()),
        collect(|s| s.primary_open.tcp),
        collect(|s| s.primary_open.tls),
        collect(|s| s.primary_open.upgrade),
    );
    println!(
        "  extra_slow_open_ms={} extra_fast_open_ms={} (tcp={} tls={} upgrade={}) slow_recovery_ms={}",
        optional(|s| s.slow_open.as_ref().map(OpenCost::total)),
        optional(|s| s.fast_open.as_ref().map(OpenCost::total)),
        optional(|s| s.fast_open.as_ref().map(|cost| cost.tcp)),
        optional(|s| s.fast_open.as_ref().map(|cost| cost.tls)),
        optional(|s| s.fast_open.as_ref().map(|cost| cost.upgrade)),
        optional(|s| s.slow_recovery),
    );
    println!(
        "  verified_stalled_bytes={slow_min}..{} peak_fast_bytes={} peak_slow_bytes={} peak_total_bytes={}",
        max(|s| s.slow_bytes),
        max(|s| s.peak_fast),
        max(|s| s.peak_slow),
        max(|s| s.peak_total),
    );
}

#[tokio::test]
async fn wss_layouts_preserve_bytes_and_bound_single_disconnect() -> Result {
    let lab = TlsLab::new()?;
    let data = Workload::new();
    for direction in 0..ENDPOINTS {
        for case in CASES {
            sample(&lab, &data, case, direction).await?;
        }
    }
    for layout in [Layout::Multiplexed, Layout::PerFlow] {
        fault(&lab, layout).await?;
    }
    Ok(())
}

#[tokio::test]
#[ignore = "opt-in WSS comparison with descriptive timing"]
async fn compare_wss_layouts() -> Result {
    let lab = TlsLab::new()?;
    let data = Workload::new();
    let (_, _, [client, server]) = timeout(TEST_TIMEOUT, lab.connect()).await??;
    println!(
        "TLS 1.3 (full handshake), TCP_NODELAY, OS socket buffers send/receive B: client={}/{}, server={}/{}",
        client.send, client.receive, server.send, server.receive,
    );
    println!("warm-up={WARMUP_ROUNDS}, counted={SAMPLES} per case, timing columns P50/P95/P99");

    let mut samples: [Vec<Sample>; CASES.len()] =
        std::array::from_fn(|_| Vec::with_capacity(SAMPLES));
    for round in 0..WARMUP_ROUNDS + SAMPLES {
        for offset in 0..CASES.len() {
            let index = (offset + round) % CASES.len();
            let case = CASES[index];
            let result = sample(&lab, &data, case, round % ENDPOINTS).await;
            if round < WARMUP_ROUNDS {
                result?;
            } else {
                match result {
                    Ok(sample) => samples[index].push(sample),
                    Err(error) => {
                        eprintln!("sample {} {case:?} failed: {error}", round - WARMUP_ROUNDS)
                    }
                }
            }
        }
    }

    for (case, samples) in CASES.into_iter().zip(&samples) {
        report(case, samples);
    }
    for layout in [Layout::Multiplexed, Layout::PerFlow] {
        fault(&lab, layout).await?;
    }
    assert!(
        samples.iter().all(|s| s.len() == SAMPLES),
        "at least one WSS sample failed"
    );
    Ok(())
}
