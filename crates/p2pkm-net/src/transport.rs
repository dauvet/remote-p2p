use crate::fsm::{FocusDecision, FocusFsm, FocusState};
use p2pkm_engine::{
    compute_effective_mouse_scale, evaluate_return_edge_push, has_left_entry_zone,
    map_hid_key_with_custom, sanitize_rel_path, ClipboardLoopGuard, ClipboardPayload, CustomKeyMap,
    KeyMapMode, PeerDisplayNode, DEFAULT_MOUSE_SPEED, DEFAULT_OVERSHOOT_PX, FILE_CHUNK_SIZE,
};
use p2pkm_hal::{ClipboardProvider, HookControl, InputInjector, RawInputEvent};
use p2pkm_proto::{
    OsKind, Packet, PeerId, RemoteDisplayRect, ScreenEdge, MAX_CLIPBOARD_TEXT_BYTES,
};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use quinn::{ClientConfig, Connection, Endpoint, ServerConfig};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::sync::{Mutex, RwLock};
use tracing::{debug, info, warn};

#[derive(Debug, Error)]
pub enum NetError {
    #[error("QUIC endpoint error: {0}")]
    Endpoint(String),
    #[error("TLS config error: {0}")]
    Tls(String),
    #[error("peer not connected")]
    PeerNotConnected,
    #[error("connection error: {0}")]
    Connection(String),
}

/// Phase 1: Skip server cert verification (Phase 4 upgrades to Noise / Pinned Ed25519 mTLS).
#[derive(Debug)]
struct SkipServerVerification;

impl rustls::client::danger::ServerCertVerifier for SkipServerVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        vec![
            rustls::SignatureScheme::ECDSA_NISTP256_SHA256,
            rustls::SignatureScheme::ED25519,
            rustls::SignatureScheme::RSA_PSS_SHA256,
        ]
    }
}

fn make_quic_configs() -> Result<(ServerConfig, ClientConfig), NetError> {
    let cert = rcgen::generate_simple_self_signed(vec!["p2pkm.local".into()])
        .map_err(|e| NetError::Tls(e.to_string()))?;
    let cert_der = CertificateDer::from(cert.cert);
    let key_der = PrivateKeyDer::try_from(cert.key_pair.serialize_der())
        .map_err(|e| NetError::Tls(e.to_string()))?;

    let provider = Arc::new(rustls::crypto::ring::default_provider());

    let server_crypto = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| NetError::Tls(e.to_string()))?
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key_der)
        .map_err(|e| NetError::Tls(e.to_string()))?;

    let mut transport_cfg = quinn::TransportConfig::default();
    transport_cfg.max_idle_timeout(Some(Duration::from_secs(30).try_into().unwrap()));
    transport_cfg.keep_alive_interval(Some(Duration::from_secs(3)));
    // LAN ultra-low-latency tuning: fast initial RTT, strict stream priority preemption
    // (`send_fairness(false)` so +100 priority clicks/keys preempt -100 background file transfers),
    // and generous datagram buffers without bufferbloat.
    transport_cfg.initial_rtt(Duration::from_millis(4));
    transport_cfg.send_fairness(false);
    transport_cfg.datagram_send_buffer_size(32 * 1024);
    transport_cfg.datagram_receive_buffer_size(Some(128 * 1024));
    let transport_cfg = Arc::new(transport_cfg);

    let mut server_cfg = ServerConfig::with_crypto(Arc::new(
        QuicServerConfig::try_from(server_crypto).map_err(|e| NetError::Tls(e.to_string()))?,
    ));
    server_cfg.transport_config(transport_cfg.clone());

    let client_crypto = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| NetError::Tls(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(SkipServerVerification))
        .with_no_client_auth();

    let mut client_cfg = ClientConfig::new(Arc::new(
        QuicClientConfig::try_from(client_crypto).map_err(|e| NetError::Tls(e.to_string()))?,
    ));
    client_cfg.transport_config(transport_cfg);

    Ok((server_cfg, client_cfg))
}

#[derive(Clone)]
pub struct PeerSession {
    pub conn: Connection,
    pub os: OsKind,
    pub hostname: String,
    pub logical_w: u32,
    pub logical_h: u32,
    pub physical_w: u32,
    pub physical_h: u32,
    pub displays: Vec<RemoteDisplayRect>,
}

pub struct MeshNode {
    pub peer_id: PeerId,
    pub os: OsKind,
    pub hostname: String,
    pub local_display: RwLock<PeerDisplayNode>,
    local_rects: RwLock<Vec<RemoteDisplayRect>>,
    keymap_mode: Arc<RwLock<KeyMapMode>>,
    custom_keymap: Arc<RwLock<CustomKeyMap>>,
    endpoint: Endpoint,
    peers: Arc<RwLock<HashMap<PeerId, PeerSession>>>,
    known_addrs: Arc<RwLock<HashMap<PeerId, SocketAddr>>>,
    manual_addrs: Arc<RwLock<Vec<SocketAddr>>>,
    fsm: Arc<Mutex<FocusFsm>>,
    hook_ctrl: Arc<HookControl>,
    injector: Arc<dyn InputInjector>,
    clipboard_guard: Arc<Mutex<ClipboardLoopGuard>>,
    clipboard_provider: Option<Arc<dyn ClipboardProvider>>,
    received_files: Arc<Mutex<Vec<(String, Vec<u8>)>>>,
    controlled_entry: std::sync::Mutex<Option<(ScreenEdge, bool, i32)>>,
    last_exit_edge: Arc<Mutex<Option<ScreenEdge>>>,
    /// Synchronous zero-await cache of active outgoing target `(PeerId, Connection)` for `MouseMove` / `MouseScroll`.
    fast_controlling: std::sync::RwLock<Option<(PeerId, Connection)>>,
    /// Synchronous zero-await cache of active incoming controller `PeerId` so datagrams never lock `fsm`.
    fast_controlled_by: std::sync::RwLock<Option<PeerId>>,
    /// Monotonic nanoseconds since `node_start` of the latest incoming packet from `fast_controlled_by`.
    last_controlled_activity_ns: AtomicU64,
    node_start: Instant,
    /// Synchronous cache of `(physical_bounds, local_rects)` for zero-await return-edge geometry.
    fast_local_geometry: std::sync::RwLock<((i32, i32, i32, i32), Vec<RemoteDisplayRect>)>,
    /// User remote pointer speed `(base_speed, adaptive_mouse_speed)`.
    mouse_speed_cfg: std::sync::RwLock<(f32, bool)>,
    return_overshoot_px: AtomicI32,
    paused: AtomicBool,
    seq: AtomicU32,
}

impl MeshNode {
    pub async fn bind(
        bind_addr: SocketAddr,
        peer_id: PeerId,
        os: OsKind,
        hostname: String,
        hook_ctrl: Arc<HookControl>,
        injector: Arc<dyn InputInjector>,
    ) -> Result<Arc<Self>, NetError> {
        let default_display = PeerDisplayNode {
            peer_id,
            hostname: hostname.clone(),
            canvas_x: 0.0,
            canvas_y: 0.0,
            logical_w: 1920.0,
            logical_h: 1080.0,
            physical_w: 1920,
            physical_h: 1080,
            scale_factor: 1.0,
            origin_x: 0,
            origin_y: 0,
        };
        Self::bind_with_options(
            bind_addr,
            peer_id,
            os,
            hostname,
            default_display,
            KeyMapMode::AltCmdSwap,
            hook_ctrl,
            injector,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn bind_with_options(
        bind_addr: SocketAddr,
        peer_id: PeerId,
        os: OsKind,
        hostname: String,
        local_display: PeerDisplayNode,
        keymap_mode: KeyMapMode,
        hook_ctrl: Arc<HookControl>,
        injector: Arc<dyn InputInjector>,
        clipboard_provider: Option<Arc<dyn ClipboardProvider>>,
    ) -> Result<Arc<Self>, NetError> {
        let (server_cfg, client_cfg) = make_quic_configs()?;
        let mut endpoint = Endpoint::server(server_cfg, bind_addr)
            .map_err(|e| NetError::Endpoint(e.to_string()))?;
        endpoint.set_default_client_config(client_cfg);

        let initial_bounds = local_display.physical_bounds();
        let node = Arc::new(Self {
            peer_id,
            os,
            hostname,
            local_display: RwLock::new(local_display),
            local_rects: RwLock::new(Vec::new()),
            keymap_mode: Arc::new(RwLock::new(keymap_mode)),
            custom_keymap: Arc::new(RwLock::new(CustomKeyMap::default())),
            endpoint,
            peers: Arc::new(RwLock::new(HashMap::new())),
            known_addrs: Arc::new(RwLock::new(HashMap::new())),
            manual_addrs: Arc::new(RwLock::new(Vec::new())),
            fsm: Arc::new(Mutex::new(FocusFsm::new(
                peer_id,
                Duration::from_millis(500),
            ))),
            hook_ctrl,
            injector,
            clipboard_guard: Arc::new(Mutex::new(ClipboardLoopGuard::new())),
            clipboard_provider,
            received_files: Arc::new(Mutex::new(Vec::new())),
            controlled_entry: std::sync::Mutex::new(None),
            last_exit_edge: Arc::new(Mutex::new(None)),
            fast_controlling: std::sync::RwLock::new(None),
            fast_controlled_by: std::sync::RwLock::new(None),
            last_controlled_activity_ns: AtomicU64::new(0),
            node_start: Instant::now(),
            fast_local_geometry: std::sync::RwLock::new((initial_bounds, Vec::new())),
            mouse_speed_cfg: std::sync::RwLock::new((DEFAULT_MOUSE_SPEED, false)),
            return_overshoot_px: AtomicI32::new(DEFAULT_OVERSHOOT_PX),
            paused: AtomicBool::new(false),
            seq: AtomicU32::new(1),
        });

        node.spawn_accept_loop();
        node.spawn_lease_watchdog();
        node.spawn_reconnect_watchdog();
        Ok(node)
    }

    #[inline(always)]
    fn now_ns(&self) -> u64 {
        self.node_start.elapsed().as_nanos() as u64
    }

    #[inline]
    fn clear_fast_focus_caches(&self) {
        if let Ok(mut g) = self.fast_controlling.write() {
            *g = None;
        }
        if let Ok(mut g) = self.fast_controlled_by.write() {
            *g = None;
        }
        if let Ok(mut g) = self.controlled_entry.lock() {
            *g = None;
        }
    }

    pub fn set_return_overshoot_px(&self, px: i32) {
        self.return_overshoot_px.store(px.max(10), Ordering::Relaxed);
    }

    pub async fn set_mouse_speed(&self, mouse_speed: f32, adaptive: bool) {
        let clamped = if mouse_speed.is_finite() {
            mouse_speed.clamp(0.3, 4.0)
        } else {
            DEFAULT_MOUSE_SPEED
        };
        if let Ok(mut g) = self.mouse_speed_cfg.write() {
            *g = (clamped, adaptive);
        }
        self.refresh_hook_mouse_scale().await;
    }

    /// Computes and applies the live effective outgoing mouse speed multiplier (accounting for
    /// user `mouse_speed` + target peer's physical resolution & multi-monitor layout when `adaptive` is on).
    pub async fn refresh_hook_mouse_scale(&self) -> f64 {
        let (base_speed, adaptive) = self
            .mouse_speed_cfg
            .read()
            .map(|g| *g)
            .unwrap_or((DEFAULT_MOUSE_SPEED, false));
        let active_target = self
            .fast_controlling
            .read()
            .ok()
            .and_then(|g| g.as_ref().map(|(pid, _)| *pid));
        let local_disp = self.local_display.read().await.clone();
        let local_rects = self.local_rects.read().await.clone();
        let peers = self.peers.read().await;
        let target_sess = active_target
            .and_then(|pid| peers.get(&pid))
            .or_else(|| peers.values().find(|s| s.conn.close_reason().is_none()));
        let scale = if let Some(sess) = target_sess {
            compute_effective_mouse_scale(
                &local_disp,
                &local_rects,
                sess.physical_w,
                sess.physical_h,
                &sess.displays,
                base_speed,
                adaptive,
            )
        } else {
            (base_speed as f64).clamp(0.3, 4.0)
        };
        self.hook_ctrl.set_mouse_scale(scale);
        scale
    }

    pub fn current_effective_mouse_scale(&self) -> f64 {
        self.hook_ctrl.mouse_scale()
    }

    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
        if paused {
            self.clear_fast_focus_caches();
        }
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    pub async fn is_peer_connected_at(&self, peer_id: &PeerId, addr: SocketAddr) -> bool {
        self.peers
            .read()
            .await
            .get(peer_id)
            .map(|s| s.conn.close_reason().is_none() && s.conn.remote_address() == addr)
            .unwrap_or(false)
    }

    pub async fn set_key_map(&self, mode: KeyMapMode, custom: CustomKeyMap) {
        *self.keymap_mode.write().await = mode;
        *self.custom_keymap.write().await = custom;
    }

    pub async fn update_local_display(&self, disp: PeerDisplayNode, rects: Vec<RemoteDisplayRect>) {
        let pkt = Packet::DisplayLayout {
            peer_id: self.peer_id,
            logical_w: disp.logical_w.round().max(1.0) as u32,
            logical_h: disp.logical_h.round().max(1.0) as u32,
            physical_w: disp.physical_w,
            physical_h: disp.physical_h,
            displays: rects.clone(),
        };
        let bounds = disp.physical_bounds();
        if let Ok(mut g) = self.fast_local_geometry.write() {
            *g = (bounds, rects.clone());
        }
        *self.local_display.write().await = disp;
        *self.local_rects.write().await = rects;
        let _ = self.refresh_hook_mouse_scale().await;
        let conns: Vec<Connection> = self
            .peers
            .read()
            .await
            .values()
            .filter(|s| s.conn.close_reason().is_none())
            .map(|s| s.conn.clone())
            .collect();
        for conn in conns {
            let _ = send_reliable(&conn, &pkt).await;
        }
    }

    pub async fn local_display_packet(&self) -> Packet {
        let ld = self.local_display.read().await;
        let rects = self.local_rects.read().await;
        Packet::DisplayLayout {
            peer_id: self.peer_id,
            logical_w: ld.logical_w.round().max(1.0) as u32,
            logical_h: ld.logical_h.round().max(1.0) as u32,
            physical_w: ld.physical_w,
            physical_h: ld.physical_h,
            displays: rects.clone(),
        }
    }

    pub async fn peer_summaries(&self) -> Vec<(PeerId, String, OsKind, SocketAddr)> {
        self.peers
            .read()
            .await
            .iter()
            .filter(|(_, s)| s.conn.close_reason().is_none())
            .map(|(id, s)| (*id, s.hostname.clone(), s.os, s.conn.remote_address()))
            .collect()
    }

    pub async fn peer_display_summaries(
        &self,
    ) -> Vec<(
        PeerId,
        String,
        OsKind,
        SocketAddr,
        u32,
        u32,
        u32,
        u32,
        Vec<RemoteDisplayRect>,
    )> {
        self.peers
            .read()
            .await
            .iter()
            .filter(|(_, s)| s.conn.close_reason().is_none())
            .map(|(id, s)| {
                (
                    *id,
                    s.hostname.clone(),
                    s.os,
                    s.conn.remote_address(),
                    s.logical_w,
                    s.logical_h,
                    s.physical_w,
                    s.physical_h,
                    s.displays.clone(),
                )
            })
            .collect()
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.endpoint.local_addr().unwrap()
    }

    pub async fn focus_state(&self) -> FocusState {
        self.fsm.lock().await.state.clone()
    }

    pub async fn connected_peers(&self) -> Vec<PeerId> {
        self.peers
            .read()
            .await
            .iter()
            .filter(|(_, s)| s.conn.close_reason().is_none())
            .map(|(id, _)| *id)
            .collect()
    }

    pub async fn register_manual_addr(&self, addr: SocketAddr) {
        let mut guard = self.manual_addrs.write().await;
        if !guard.contains(&addr) {
            guard.push(addr);
        }
    }

    pub async fn close_all_connections(&self) {
        self.clear_fast_focus_caches();
        let sessions: Vec<PeerSession> = self.peers.write().await.drain().map(|(_, v)| v).collect();
        for s in sessions {
            s.conn.close(0u32.into(), b"reset");
        }
    }

    /// Actively probes all connected peers with a short-timeout heartbeat stream,
    /// immediately pruning dead peers and resetting focus if the active peer dropped,
    /// then attempts quick reconnects to known/manual addresses.
    pub async fn refresh_peers(self: &Arc<Self>) {
        let snapshot: Vec<(PeerId, Connection)> = self
            .peers
            .read()
            .await
            .iter()
            .map(|(pid, sess)| (*pid, sess.conn.clone()))
            .collect();

        let hb_bytes = Packet::Heartbeat {
            epoch: 0,
            timestamp_us: 0,
        }
        .to_bytes();

        let mut join_set = tokio::task::JoinSet::new();
        for (pid, conn) in snapshot {
            let bytes = hb_bytes.clone();
            join_set.spawn(async move {
                if conn.close_reason().is_some() {
                    return (pid, conn, false);
                }
                let alive = tokio::time::timeout(Duration::from_millis(500), async {
                    let mut send = conn.open_uni().await.ok()?;
                    send.write_all(&bytes).await.ok()?;
                    send.finish().ok()?;
                    send.stopped().await.ok()?;
                    Some(())
                })
                .await
                .ok()
                .flatten()
                .is_some();
                let ok = alive && conn.close_reason().is_none();
                (pid, conn, ok)
            });
        }

        let mut dead_peers = Vec::new();
        while let Some(res) = join_set.join_next().await {
            if let Ok((pid, conn, alive)) = res {
                if !alive {
                    conn.close(0u32.into(), b"refresh-probe-timeout");
                    dead_peers.push(pid);
                }
            }
        }

        if !dead_peers.is_empty() {
            {
                let mut peers = self.peers.write().await;
                for pid in &dead_peers {
                    peers.remove(pid);
                }
            }
            let mut fsm = self.fsm.lock().await;
            let should_reset = match fsm.state {
                FocusState::Controlling { target_peer, .. } => dead_peers.contains(&target_peer),
                FocusState::Controlled { controller_peer, .. } => {
                    dead_peers.contains(&controller_peer)
                }
                FocusState::Local => false,
            };
            if should_reset {
                warn!(?dead_peers, "Refresh detected dead active peer -> resetting focus to LOCAL");
                fsm.force_local();
                self.clear_fast_focus_caches();
                self.hook_ctrl.set_suppressed(false);
                self.injector.release_all_held();
            }
        }

        // Also attempt quick reconnects for known/manual peers that aren't currently connected.
        let mut addrs_to_try = Vec::new();
        {
            let peers = self.peers.read().await;
            let known = self.known_addrs.read().await;
            for (pid, addr) in known.iter() {
                if !peers.contains_key(pid) {
                    addrs_to_try.push(*addr);
                }
            }
            let manual = self.manual_addrs.read().await;
            for addr in manual.iter() {
                if !addrs_to_try.contains(addr) {
                    addrs_to_try.push(*addr);
                }
            }
        }
        let mut reconn_set = tokio::task::JoinSet::new();
        for addr in addrs_to_try {
            let me = Arc::clone(self);
            reconn_set.spawn(async move {
                let _ = tokio::time::timeout(Duration::from_millis(500), me.connect_peer(addr)).await;
            });
        }
        while reconn_set.join_next().await.is_some() {}
    }

    pub async fn connect_peer(self: &Arc<Self>, addr: SocketAddr) -> Result<PeerId, NetError> {
        let connecting = self
            .endpoint
            .connect(addr, "p2pkm.local")
            .map_err(|e| NetError::Connection(e.to_string()))?;
        let conn = connecting
            .await
            .map_err(|e| NetError::Connection(e.to_string()))?;

        // Send Hello
        let hello = Packet::Hello {
            peer_id: self.peer_id,
            os: self.os,
            hostname: self.hostname.clone(),
        };
        send_reliable(&conn, &hello).await?;

        // Wait for peer's Hello on first uni stream
        let mut recv = conn
            .accept_uni()
            .await
            .map_err(|e| NetError::Connection(e.to_string()))?;
        let bytes = recv
            .read_to_end(4096)
            .await
            .map_err(|e| NetError::Connection(e.to_string()))?;
        let pkt = Packet::decode(&bytes).map_err(|e| NetError::Connection(e.to_string()))?;
        let (remote_id, remote_os, remote_host) = match pkt {
            Packet::Hello {
                peer_id,
                os,
                hostname,
            } => (peer_id, os, hostname),
            _ => return Err(NetError::Connection("expected Hello".into())),
        };

        {
            let mut known = self.known_addrs.write().await;
            known.retain(|pid, a| *a != addr || *pid == remote_id);
            known.insert(remote_id, addr);
        }
        {
            let mut peers = self.peers.write().await;
            let (lw, lh, pw, ph, prev_displays) = peers
                .get(&remote_id)
                .map(|prev| {
                    if prev.conn.stable_id() != conn.stable_id() {
                        prev.conn.close(0u32.into(), b"replaced");
                    }
                    (
                        prev.logical_w,
                        prev.logical_h,
                        prev.physical_w,
                        prev.physical_h,
                        prev.displays.clone(),
                    )
                })
                .unwrap_or((1920, 1080, 1920, 1080, Vec::new()));
            peers.insert(
                remote_id,
                PeerSession {
                    conn: conn.clone(),
                    os: remote_os,
                    hostname: remote_host,
                    logical_w: lw,
                    logical_h: lh,
                    physical_w: pw,
                    physical_h: ph,
                    displays: prev_displays,
                },
            );
        }
        if let Ok(mut g) = self.fast_controlling.write() {
            if let Some((pid, c)) = g.as_mut() {
                if *pid == remote_id {
                    *c = conn.clone();
                }
            }
        }
        self.spawn_peer_loops(remote_id, conn.clone());
        let layout_pkt = self.local_display_packet().await;
        let _ = send_reliable(&conn, &layout_pkt).await;
        let _ = self.refresh_hook_mouse_scale().await;
        Ok(remote_id)
    }

    pub async fn register_peer_addr(&self, peer_id: PeerId, addr: SocketAddr) {
        self.known_addrs.write().await.insert(peer_id, addr);
    }

    pub async fn request_focus(
        &self,
        target_peer: PeerId,
        entry_edge: ScreenEdge,
        edge_ratio: f32,
    ) -> Result<(), NetError> {
        if self.is_paused() {
            return Ok(());
        }
        let conn = self
            .peers
            .read()
            .await
            .get(&target_peer)
            .map(|s| s.conn.clone())
            .ok_or(NetError::PeerNotConnected)?;

        let epoch = {
            let mut fsm = self.fsm.lock().await;
            fsm.begin_outgoing_request()
        };
        if let Some(epoch) = epoch {
            *self.last_exit_edge.lock().await = Some(entry_edge.opposite());
            let pkt = Packet::FocusRequest {
                epoch,
                from_peer: self.peer_id,
                entry_edge,
                edge_ratio,
            };
            send_reliable(&conn, &pkt).await?;
        }
        Ok(())
    }

    pub async fn revoke_focus(&self, reason: u8) {
        let (target, epoch) = {
            let mut fsm = self.fsm.lock().await;
            let ep = fsm.epoch;
            let prev = fsm.force_local();
            (prev, ep)
        };
        self.clear_fast_focus_caches();
        self.hook_ctrl.set_suppressed(false);
        self.injector.release_all_held();
        if let Some(peer) = target {
            if let Some(sess) = self.peers.read().await.get(&peer).cloned() {
                let _ = send_reliable(&sess.conn, &Packet::FocusRevoke { epoch, reason }).await;
            }
        }
    }

    /// Called when the local user physically moves/clicks their mouse or presses a key
    /// while this machine is `Controlled` by a remote peer: immediately reclaims `Local`
    /// and notifies the remote controller to unpark/stop streaming.
    pub async fn preempt_if_controlled(&self) {
        let is_controlled = self
            .fast_controlled_by
            .read()
            .map(|g| g.is_some())
            .unwrap_or(false)
            || matches!(self.fsm.lock().await.state, FocusState::Controlled { .. });
        if is_controlled {
            info!("Local physical input detected while CONTROLLED -> preempting to LOCAL");
            self.revoke_focus(1).await;
        }
    }

    pub async fn broadcast_clipboard_text(&self, text: &str) {
        if self.is_paused() {
            return;
        }
        let payload = ClipboardPayload::Text(text.to_string());
        let is_new = {
            let mut guard = self.clipboard_guard.lock().await;
            guard.on_local_change(&payload).is_some()
        };
        if !is_new {
            return;
        }
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let pkt = Packet::ClipboardText {
            seq,
            text: text.to_string(),
        };
        let sessions: Vec<PeerSession> = self.peers.read().await.values().cloned().collect();
        for sess in sessions {
            if let Err(e) =
                send_reliable_with_timeout(&sess.conn, &pkt, Duration::from_secs(5)).await
            {
                warn!(
                    hostname = %sess.hostname,
                    bytes = text.len(),
                    ?e,
                    "Failed to send clipboard text to peer"
                );
            }
        }
    }

    pub fn staging_dir() -> std::path::PathBuf {
        #[cfg(target_os = "windows")]
        {
            // Avoid C:\Windows\Temp when running as LocalSystem service (unreadable by Explorer).
            // C:\Users\Public\P2P_Drop is readable and writable by both LocalSystem and normal users.
            if let Ok(public_dir) = std::env::var("PUBLIC") {
                return std::path::PathBuf::from(public_dir).join("P2P_Drop");
            }
            if let Ok(progdata) = std::env::var("PROGRAMDATA") {
                return std::path::PathBuf::from(progdata).join("p2premote").join("drop");
            }
            std::env::temp_dir().join("p2pkm_drop")
        }
        #[cfg(not(target_os = "windows"))]
        {
            // Use $TMPDIR/p2pkm_drop on macOS/Linux instead of ~/Downloads/P2P_Drop so macOS TCC
            // (Downloads Folder protection) never blocks File::create with EPERM.
            std::env::temp_dir().join("p2pkm_drop")
        }
    }

    /// Streams copied files and recursive folders to all connected peers in 256KB chunks
    /// directly from disk, then notifies them to stage the root paths into their OS clipboard.
    pub async fn broadcast_copied_paths(&self, paths: &[std::path::PathBuf]) {
        if self.is_paused() || paths.is_empty() {
            warn!(paused = self.is_paused(), count = paths.len(), "Skipping broadcast_copied_paths (paused or empty)");
            return;
        }
        let peer_ids: Vec<PeerId> = self.connected_peers().await;
        if peer_ids.is_empty() {
            warn!(?paths, "Skipping broadcast_copied_paths (no connected peers)");
            return;
        }

        let mut root_names = Vec::new();
        let mut files_to_send: Vec<(String, std::path::PathBuf)> = Vec::new();
        let mut offer_items = Vec::new();

        for p in paths {
            if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                root_names.push(name.to_string());
                let is_dir = p.is_dir();
                // Normalize directory size to 0 so Windows & macOS produce identical BLAKE3 hashes.
                let size = if is_dir {
                    0
                } else {
                    std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
                };
                offer_items.push(p2pkm_engine::FileOfferItem {
                    name: name.to_string(),
                    size,
                    is_dir,
                });
                collect_files_recursive(p, name, &mut files_to_send);
            }
        }
        if files_to_send.is_empty() {
            warn!(?paths, "Skipping broadcast_copied_paths (no readable files collected — e.g. empty folder or inaccessible path)");
            return;
        }

        let payload = ClipboardPayload::FileOffer(offer_items);
        let is_new = {
            let mut guard = self.clipboard_guard.lock().await;
            guard.on_local_change(&payload).is_some()
        };
        if !is_new {
            info!(roots = ?root_names, "Suppressed copied files echo via ClipboardLoopGuard");
            return;
        }

        info!(
            roots = ?root_names,
            file_count = files_to_send.len(),
            peers = peer_ids.len(),
            "Broadcasting copied files to connected peers"
        );

        let mut any_peer_ok = false;
        for pid in peer_ids {
            let mut all_ok = true;
            for (rel_path, full_path) in &files_to_send {
                if let Err(e) = self.send_file_from_disk(pid, rel_path, full_path).await {
                    warn!(?pid, %rel_path, ?e, "Failed to stream file to peer");
                    all_ok = false;
                    break;
                }
            }
            if all_ok {
                if let Some(sess) = self.peers.read().await.get(&pid).cloned() {
                    let seq = self.seq.fetch_add(1, Ordering::Relaxed);
                    match send_reliable_with_timeout(
                        &sess.conn,
                        &Packet::ClipboardFilesStaged {
                            seq,
                            root_names: root_names.clone(),
                        },
                        Duration::from_secs(5),
                    )
                    .await
                    {
                        Ok(()) => {
                            any_peer_ok = true;
                            info!(hostname = %sess.hostname, roots = ?root_names, "Notified peer of staged clipboard files");
                        }
                        Err(e) => {
                            warn!(hostname = %sess.hostname, ?e, "Failed to send ClipboardFilesStaged packet");
                        }
                    }
                }
            }
        }

        if !any_peer_ok {
            // Allow retrying the same files if all peer transfers failed.
            let mut guard = self.clipboard_guard.lock().await;
            *guard = ClipboardLoopGuard::new();
        }
    }

    pub async fn send_file_from_disk(
        &self,
        target_peer: PeerId,
        rel_path: &str,
        full_path: &std::path::Path,
    ) -> Result<[u8; 32], NetError> {
        use tokio::io::AsyncReadExt;

        let conn = self
            .peers
            .read()
            .await
            .get(&target_peer)
            .map(|s| s.conn.clone())
            .ok_or(NetError::PeerNotConnected)?;

        let mut file = tokio::fs::File::open(full_path)
            .await
            .map_err(|e| NetError::Connection(e.to_string()))?;
        let file_size = file
            .metadata()
            .await
            .map_err(|e| NetError::Connection(e.to_string()))?
            .len();

        // Stream pass 1: compute BLAKE3 hash without loading file into RAM
        let mut hasher = blake3::Hasher::new();
        let mut buf = vec![0u8; FILE_CHUNK_SIZE];
        loop {
            let n = file
                .read(&mut buf)
                .await
                .map_err(|e| NetError::Connection(e.to_string()))?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            // Yield between 256KB chunks so real-time mouse/keyboard tasks never stall on worker threads.
            tokio::task::yield_now().await;
        }
        let hash = *hasher.finalize().as_bytes();

        // Stream pass 2: rewind and stream 256KB chunks over low-priority QUIC stream
        use tokio::io::AsyncSeekExt;
        file.seek(std::io::SeekFrom::Start(0))
            .await
            .map_err(|e| NetError::Connection(e.to_string()))?;

        let (mut send, mut recv) = tokio::time::timeout(Duration::from_secs(5), conn.open_bi())
            .await
            .map_err(|_| NetError::Connection("open_bi timed out".into()))?
            .map_err(|e| NetError::Connection(e.to_string()))?;
        let _ = send.set_priority(-100);

        let path_bytes = rel_path.as_bytes();
        let path_len = path_bytes.len().min(u16::MAX as usize) as u16;
        let mut header = Vec::with_capacity(2 + path_len as usize + 8 + 32);
        header.extend_from_slice(&path_len.to_le_bytes());
        header.extend_from_slice(&path_bytes[..path_len as usize]);
        header.extend_from_slice(&file_size.to_le_bytes());
        header.extend_from_slice(&hash);

        send.write_all(&header)
            .await
            .map_err(|e| NetError::Connection(e.to_string()))?;

        loop {
            let n = file
                .read(&mut buf)
                .await
                .map_err(|e| NetError::Connection(e.to_string()))?;
            if n == 0 {
                break;
            }
            send.write_all(&buf[..n])
                .await
                .map_err(|e| NetError::Connection(e.to_string()))?;
        }
        send.finish()
            .map_err(|e| NetError::Connection(e.to_string()))?;

        let mut ack = [0u8; 1];
        tokio::time::timeout(Duration::from_secs(15), recv.read_exact(&mut ack))
            .await
            .map_err(|_| NetError::Connection("file transfer ack timed out".into()))?
            .map_err(|e| NetError::Connection(e.to_string()))?;
        if ack[0] != 0x01 {
            return Err(NetError::Connection("file transfer rejected".into()));
        }
        Ok(hash)
    }

    pub async fn take_received_files(&self) -> Vec<(String, Vec<u8>)> {
        let mut guard = self.received_files.lock().await;
        std::mem::take(&mut *guard)
    }

    /// Streams a file over a dedicated QUIC bidirectional stream with 256KB chunks and BLAKE3 verification.
    pub async fn send_file(
        &self,
        target_peer: PeerId,
        rel_path: &str,
        data: &[u8],
    ) -> Result<[u8; 32], NetError> {
        let conn = self
            .peers
            .read()
            .await
            .get(&target_peer)
            .map(|s| s.conn.clone())
            .ok_or(NetError::PeerNotConnected)?;

        let hash = *blake3::hash(data).as_bytes();
        let (mut send, mut recv) = tokio::time::timeout(Duration::from_secs(5), conn.open_bi())
            .await
            .map_err(|_| NetError::Connection("open_bi timed out".into()))?
            .map_err(|e| NetError::Connection(e.to_string()))?;
        let _ = send.set_priority(-100);

        let path_bytes = rel_path.as_bytes();
        let path_len = path_bytes.len().min(u16::MAX as usize) as u16;
        let mut header = Vec::with_capacity(2 + path_len as usize + 8 + 32);
        header.extend_from_slice(&path_len.to_le_bytes());
        header.extend_from_slice(&path_bytes[..path_len as usize]);
        header.extend_from_slice(&(data.len() as u64).to_le_bytes());
        header.extend_from_slice(&hash);

        send.write_all(&header)
            .await
            .map_err(|e| NetError::Connection(e.to_string()))?;

        for chunk in data.chunks(FILE_CHUNK_SIZE) {
            send.write_all(chunk)
                .await
                .map_err(|e| NetError::Connection(e.to_string()))?;
        }
        send.finish()
            .map_err(|e| NetError::Connection(e.to_string()))?;

        let mut ack = [0u8; 1];
        tokio::time::timeout(Duration::from_secs(15), recv.read_exact(&mut ack))
            .await
            .map_err(|_| NetError::Connection("file transfer ack timed out".into()))?
            .map_err(|e| NetError::Connection(e.to_string()))?;
        if ack[0] != 0x01 {
            return Err(NetError::Connection("file transfer rejected or checksum failed".into()));
        }
        Ok(hash)
    }

    /// Synchronous, zero-await, zero-heap-clone fast-path for outgoing `MouseMove` datagrams.
    #[inline]
    pub fn send_mouse_move_fast(&self, dx: i32, dy: i32) -> bool {
        if self.is_paused() || (dx == 0 && dy == 0) {
            return false;
        }
        let conn = {
            let Ok(guard) = self.fast_controlling.read() else {
                return false;
            };
            let Some((_, ref c)) = *guard else {
                return false;
            };
            c.clone()
        };
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let bytes = Packet::encode_mouse_move_fast(
            seq,
            dx.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
            dy.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
            0,
        );
        conn.send_datagram(bytes).is_ok()
    }

    /// Synchronous, zero-await, zero-heap-clone fast-path for outgoing `MouseScroll` datagrams.
    #[inline]
    pub fn send_mouse_scroll_fast(&self, dx: i32, dy: i32) -> bool {
        if self.is_paused() || (dx == 0 && dy == 0) {
            return false;
        }
        let conn = {
            let Ok(guard) = self.fast_controlling.read() else {
                return false;
            };
            let Some((_, ref c)) = *guard else {
                return false;
            };
            c.clone()
        };
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let bytes = Packet::encode_mouse_scroll_fast(
            seq,
            dx.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
            dy.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
        );
        conn.send_datagram(bytes).is_ok()
    }

    pub async fn send_input_event(&self, ev: RawInputEvent) {
        if matches!(ev, RawInputEvent::PanicHotkey) {
            self.revoke_focus(1).await;
            return;
        }
        if self.is_paused() {
            return;
        }
        match ev {
            RawInputEvent::MouseMove { dx, dy, .. } => {
                if self.send_mouse_move_fast(dx, dy) {
                    return;
                }
            }
            RawInputEvent::MouseScroll { dx, dy } => {
                if self.send_mouse_scroll_fast(dx, dy) {
                    return;
                }
            }
            _ => {}
        }

        let target = {
            let fsm = self.fsm.lock().await;
            match fsm.state {
                FocusState::Controlling { target_peer, .. } => Some(target_peer),
                _ => None,
            }
        };
        let Some(target) = target else { return };
        let (conn, remote_os) = {
            let peers = self.peers.read().await;
            let Some(sess) = peers.get(&target) else {
                return;
            };
            (sess.conn.clone(), sess.os)
        };

        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        match ev {
            RawInputEvent::MouseMove { dx, dy, .. } => {
                let bytes = Packet::encode_mouse_move_fast(
                    seq,
                    dx.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
                    dy.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
                    0,
                );
                let _ = conn.send_datagram(bytes);
            }
            RawInputEvent::MouseButton { button, pressed } => {
                let _ = send_reliable(&conn, &Packet::MouseButton { seq, button, pressed }).await;
            }
            RawInputEvent::MouseScroll { dx, dy } => {
                let bytes = Packet::encode_mouse_scroll_fast(
                    seq,
                    dx.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
                    dy.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
                );
                let _ = conn.send_datagram(bytes);
            }
            RawInputEvent::Key { hid_usage, pressed } => {
                let mode = *self.keymap_mode.read().await;
                let custom = self.custom_keymap.read().await;
                let mapped =
                    map_hid_key_with_custom(hid_usage, self.os, remote_os, mode, &custom);
                let _ = send_reliable(
                    &conn,
                    &Packet::KeyEvent {
                        seq,
                        hid_usage: mapped,
                        pressed,
                    },
                )
                .await;
            }
            RawInputEvent::PanicHotkey | RawInputEvent::PauseHotkey => {}
        }
    }

    fn spawn_accept_loop(self: &Arc<Self>) {
        let me = Arc::clone(self);
        tokio::spawn(async move {
            while let Some(incoming) = me.endpoint.accept().await {
                let node = Arc::clone(&me);
                tokio::spawn(async move {
                    let Ok(conn) = incoming.await else { return };
                    // Read Hello
                    let Ok(mut recv) = conn.accept_uni().await else { return };
                    let Ok(bytes) = recv.read_to_end(4096).await else { return };
                    let Ok(Packet::Hello { peer_id, os, hostname }) = Packet::decode(&bytes) else {
                        return;
                    };
                    info!(?peer_id, %hostname, "Accepted QUIC peer");
                    // Reply with our Hello
                    let hello = Packet::Hello {
                        peer_id: node.peer_id,
                        os: node.os,
                        hostname: node.hostname.clone(),
                    };
                    if send_reliable(&conn, &hello).await.is_err() {
                        return;
                    }
                    {
                        let mut peers = node.peers.write().await;
                        let (lw, lh, pw, ph, prev_displays) = peers
                            .get(&peer_id)
                            .map(|prev| {
                                if prev.conn.stable_id() != conn.stable_id() {
                                    prev.conn.close(0u32.into(), b"replaced");
                                }
                                (
                                    prev.logical_w,
                                    prev.logical_h,
                                    prev.physical_w,
                                    prev.physical_h,
                                    prev.displays.clone(),
                                )
                            })
                            .unwrap_or((1920, 1080, 1920, 1080, Vec::new()));
                        peers.insert(
                            peer_id,
                            PeerSession {
                                conn: conn.clone(),
                                os,
                                hostname,
                                logical_w: lw,
                                logical_h: lh,
                                physical_w: pw,
                                physical_h: ph,
                                displays: prev_displays,
                            },
                        );
                    }
                    if let Ok(mut g) = node.fast_controlling.write() {
                        if let Some((pid, c)) = g.as_mut() {
                            if *pid == peer_id {
                                *c = conn.clone();
                            }
                        }
                    }
                    node.spawn_peer_loops(peer_id, conn.clone());
                    let layout_pkt = node.local_display_packet().await;
                    let _ = send_reliable(&conn, &layout_pkt).await;
                    let _ = node.refresh_hook_mouse_scale().await;
                });
            }
        });
    }

    fn spawn_peer_loops(self: &Arc<Self>, remote_id: PeerId, conn: Connection) {
        // Datagram loop (MouseMove, Heartbeat)
        let me_dgram = Arc::clone(self);
        let conn_dgram = conn.clone();
        tokio::spawn(async move {
            while let Ok(bytes) = conn_dgram.read_datagram().await {
                if let Ok(pkt) = Packet::decode(&bytes) {
                    me_dgram.handle_packet(remote_id, &conn_dgram, pkt).await;
                }
            }
        });

        // Reliable uni-stream loop (Focus, Keys, Buttons, Scroll, Clipboard)
        const MAX_UNI_PACKET_BYTES: usize = MAX_CLIPBOARD_TEXT_BYTES + 1024;
        let me_stream = Arc::clone(self);
        let conn_stream = conn.clone();
        tokio::spawn(async move {
            while let Ok(mut recv) = conn_stream.accept_uni().await {
                match recv.read_to_end(MAX_UNI_PACKET_BYTES).await {
                    Ok(bytes) => match Packet::decode(&bytes) {
                        Ok(pkt) => me_stream.handle_packet(remote_id, &conn_stream, pkt).await,
                        Err(e) => warn!(
                            ?remote_id,
                            bytes = bytes.len(),
                            ?e,
                            "Failed to decode reliable uni-stream packet"
                        ),
                    },
                    Err(e) => warn!(?remote_id, ?e, "Failed to read reliable uni-stream packet"),
                }
            }
            debug!(?remote_id, "Peer stream loop closed");
            let mut peers = me_stream.peers.write().await;
            if let Some(sess) = peers.get(&remote_id) {
                if sess.conn.stable_id() == conn_stream.stable_id() {
                    peers.remove(&remote_id);
                }
            }
        });

        // Bidirectional stream loop (Chunked File Transfers)
        let me_bi = Arc::clone(self);
        let conn_bi = conn;
        tokio::spawn(async move {
            while let Ok((mut send, mut recv)) = conn_bi.accept_bi().await {
                let node = Arc::clone(&me_bi);
                tokio::spawn(async move {
                    if node.is_paused() {
                        let _ = send.write_all(&[0x00]).await;
                        let _ = send.finish();
                        return;
                    }
                    let mut len_buf = [0u8; 2];
                    if recv.read_exact(&mut len_buf).await.is_err() {
                        return;
                    }
                    let path_len = u16::from_le_bytes(len_buf) as usize;
                    let mut path_buf = vec![0u8; path_len];
                    if recv.read_exact(&mut path_buf).await.is_err() {
                        return;
                    }
                    let Ok(rel_str) = std::str::from_utf8(&path_buf) else {
                        let _ = send.write_all(&[0x00]).await;
                        return;
                    };
                    let Ok(clean_path) = sanitize_rel_path(rel_str) else {
                        let _ = send.write_all(&[0x00]).await;
                        return;
                    };
                    let mut size_buf = [0u8; 8];
                    let mut hash_buf = [0u8; 32];
                    if recv.read_exact(&mut size_buf).await.is_err()
                        || recv.read_exact(&mut hash_buf).await.is_err()
                    {
                        return;
                    }
                    let file_size = u64::from_le_bytes(size_buf) as usize;
                    let dest_path = Self::staging_dir().join(&clean_path);
                    if let Some(parent) = dest_path.parent() {
                        if let Err(e) = tokio::fs::create_dir_all(parent).await {
                            warn!(path = %parent.display(), ?e, "Failed to create staging directory");
                        }
                    }
                    if dest_path.is_dir() {
                        let _ = tokio::fs::remove_dir_all(&dest_path).await;
                    }
                    let mut out_file = match tokio::fs::File::create(&dest_path).await {
                        Ok(f) => f,
                        Err(e) => {
                            warn!(path = %dest_path.display(), ?e, "Failed to create staged file");
                            let _ = send.write_all(&[0x00]).await;
                            let _ = send.finish();
                            return;
                        }
                    };

                    use tokio::io::AsyncWriteExt;
                    let mut hasher = blake3::Hasher::new();
                    let mut small_buf = if file_size <= 4 * 1024 * 1024 {
                        Some(Vec::with_capacity(file_size))
                    } else {
                        None
                    };
                    let mut buf = vec![0u8; FILE_CHUNK_SIZE];
                    loop {
                        match recv.read(&mut buf).await {
                            Ok(Some(n)) => {
                                hasher.update(&buf[..n]);
                                if out_file.write_all(&buf[..n]).await.is_err() {
                                    let _ = send.write_all(&[0x00]).await;
                                    return;
                                }
                                if let Some(sb) = small_buf.as_mut() {
                                    sb.extend_from_slice(&buf[..n]);
                                }
                            }
                            Ok(None) => break,
                            Err(_) => return,
                        }
                    }
                    let _ = out_file.flush().await;
                    let actual_hash = *hasher.finalize().as_bytes();
                    if actual_hash == hash_buf {
                        if let Some(data) = small_buf {
                            node.received_files
                                .lock()
                                .await
                                .push((clean_path.to_string_lossy().into_owned(), data));
                        }
                        let _ = send.write_all(&[0x01]).await;
                        let _ = send.finish();
                    } else {
                        let _ = tokio::fs::remove_file(&dest_path).await;
                        let _ = send.write_all(&[0x00]).await;
                        let _ = send.finish();
                    }
                });
            }
        });
    }

    fn spawn_lease_watchdog(self: &Arc<Self>) {
        let me = Arc::clone(self);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(100));
            loop {
                interval.tick().await;
                let now = Instant::now();
                let (is_controlling, is_controlled, target, epoch) = {
                    let mut fsm = me.fsm.lock().await;
                    // Sync lock-free atomic datagram activity timestamp into FocusFsm before lease check
                    if let FocusState::Controlled { controller_peer, .. } = fsm.state {
                        let elapsed_ns = me
                            .now_ns()
                            .saturating_sub(me.last_controlled_activity_ns.load(Ordering::Relaxed));
                        if let Some(synced_instant) = now.checked_sub(Duration::from_nanos(elapsed_ns))
                        {
                            fsm.refresh_controlled_activity(controller_peer, synced_instant);
                        }
                    }
                    if fsm.check_lease_timeout(now) {
                        warn!("Lease/Heartbeat timed out -> reclaiming LOCAL control & releasing held keys");
                        me.clear_fast_focus_caches();
                        me.hook_ctrl.set_suppressed(false);
                        me.injector.release_all_held();
                    }
                    match fsm.state {
                        FocusState::Controlling {
                            target_peer, epoch, ..
                        } => (true, false, Some(target_peer), epoch),
                        FocusState::Controlled { .. } => (false, true, None, fsm.epoch),
                        FocusState::Local => (false, false, None, fsm.epoch),
                    }
                };
                if is_controlled {
                    me.injector.poll_desktop_health();
                }
                if me.is_paused() && (is_controlling || is_controlled) {
                    warn!("Node is paused while focus active -> revoking focus to LOCAL");
                    me.revoke_focus(1).await;
                    continue;
                }
                if is_controlled && !me.injector.is_desktop_interactive() {
                    warn!("Local desktop became locked/non-interactive while CONTROLLED -> revoking focus back to peer");
                    me.revoke_focus(2).await;
                }
                if is_controlling {
                    if let Some(peer) = target {
                        let conn_opt = me
                            .fast_controlling
                            .read()
                            .ok()
                            .and_then(|g| {
                                g.as_ref()
                                    .filter(|(pid, _)| *pid == peer)
                                    .map(|(_, c)| c.clone())
                            });
                        let conn_opt = match conn_opt {
                            Some(c) => Some(c),
                            None => me.peers.read().await.get(&peer).map(|s| s.conn.clone()),
                        };
                        if let Some(conn) = conn_opt {
                            let hb = Packet::Heartbeat {
                                epoch,
                                timestamp_us: 0,
                            };
                            let _ = conn.send_datagram(hb.to_bytes());
                        }
                    }
                }
            }
        });
    }

    /// Periodically checks connection health every 2 seconds, cleans up dead sessions,
    /// resets focus if the active peer dropped, and auto-reconnects to known peers.
    fn spawn_reconnect_watchdog(self: &Arc<Self>) {
        let me = Arc::clone(self);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(2));
            loop {
                interval.tick().await;

                // 1. Prune closed connections
                let mut dead_peers = Vec::new();
                {
                    let mut peers = me.peers.write().await;
                    peers.retain(|pid, sess| {
                        if sess.conn.close_reason().is_some() {
                            dead_peers.push(*pid);
                            false
                        } else {
                            true
                        }
                    });
                }

                if !dead_peers.is_empty() {
                    let mut fsm = me.fsm.lock().await;
                    let should_reset = match fsm.state {
                        FocusState::Controlling { target_peer, .. } => {
                            dead_peers.contains(&target_peer)
                        }
                        FocusState::Controlled {
                            controller_peer, ..
                        } => dead_peers.contains(&controller_peer),
                        FocusState::Local => false,
                    };
                    if should_reset {
                        warn!(?dead_peers, "Active peer disconnected -> resetting focus to LOCAL");
                        fsm.force_local();
                        me.clear_fast_focus_caches();
                        me.hook_ctrl.set_suppressed(false);
                        me.injector.release_all_held();
                    }
                }

                // 2. Reconnect to any known peer that is currently disconnected
                //    (skip & prune stale PeerIds whose IP:Port already has a live connection under a newer PeerId)
                let to_reconnect: Vec<(PeerId, SocketAddr)> = {
                    let peers = me.peers.read().await;
                    let mut known = me.known_addrs.write().await;
                    let live_addrs: std::collections::HashSet<SocketAddr> = peers
                        .values()
                        .filter(|s| s.conn.close_reason().is_none())
                        .map(|s| s.conn.remote_address())
                        .collect();
                    known.retain(|pid, addr| peers.contains_key(pid) || !live_addrs.contains(addr));
                    known
                        .iter()
                        .filter(|(pid, _)| !peers.contains_key(*pid))
                        .map(|(pid, addr)| (*pid, *addr))
                        .collect()
                };

                for (pid, addr) in to_reconnect {
                    let node = Arc::clone(&me);
                    tokio::spawn(async move {
                        debug!(?pid, %addr, "Attempting auto-reconnect to peer");
                        match tokio::time::timeout(Duration::from_secs(2), node.connect_peer(addr))
                            .await
                        {
                            Ok(Ok(id)) => info!(?id, %addr, "Auto-reconnected to peer"),
                            Ok(Err(e)) => debug!(?pid, %addr, ?e, "Auto-reconnect failed"),
                            Err(_) => debug!(?pid, %addr, "Auto-reconnect timed out"),
                        }
                    });
                }

                // 3. Retry manual --peer addresses if not yet connected
                let manual: Vec<SocketAddr> = me.manual_addrs.read().await.clone();
                if !manual.is_empty() && me.peers.read().await.is_empty() {
                    for addr in manual {
                        let node = Arc::clone(&me);
                        tokio::spawn(async move {
                            let _ = tokio::time::timeout(
                                Duration::from_secs(2),
                                node.connect_peer(addr),
                            )
                            .await;
                        });
                    }
                }
            }
        });
    }

    async fn handle_packet(&self, remote_id: PeerId, conn: &Connection, pkt: Packet) {
        match pkt {
            Packet::FocusRequest {
                epoch,
                from_peer,
                entry_edge,
                edge_ratio,
            } => {
                if self.is_paused() || !self.injector.is_desktop_interactive() {
                    warn!(
                        paused = self.is_paused(),
                        interactive = self.injector.is_desktop_interactive(),
                        "Rejecting FocusRequest: node is paused or on locked/secure desktop"
                    );
                    let _ = send_reliable(
                        conn,
                        &Packet::FocusReject {
                            epoch,
                            current_controller: self.peer_id,
                        },
                    )
                    .await;
                    return;
                }
                let decision = {
                    let mut fsm = self.fsm.lock().await;
                    fsm.on_incoming_focus_request(from_peer, epoch, Instant::now())
                };
                match decision {
                    FocusDecision::Granted { epoch } => {
                        info!(?from_peer, ?entry_edge, edge_ratio, "Focus granted -> CONTROLLED");
                        if let Ok(mut g) = self.fast_controlling.write() {
                            *g = None;
                        }
                        self.last_controlled_activity_ns
                            .store(self.now_ns(), Ordering::Relaxed);
                        if let Ok(mut g) = self.fast_controlled_by.write() {
                            *g = Some(from_peer);
                        }
                        self.hook_ctrl.set_suppressed(false);
                        if let Ok(mut g) = self.controlled_entry.lock() {
                            *g = Some((entry_edge, false, 0));
                        }
                        let (wx, wy) = {
                            let ld = self.local_display.read().await;
                            let rects = self.local_rects.read().await;
                            ld.entry_to_physical_for_displays(entry_edge, edge_ratio, &rects)
                        };
                        self.injector.inject_mouse_abs(wx, wy);
                        let _ = send_reliable(
                            conn,
                            &Packet::FocusAck {
                                epoch,
                                target_peer: self.peer_id,
                            },
                        )
                        .await;
                    }
                    FocusDecision::Rejected {
                        current_controller,
                        epoch,
                    } => {
                        let _ = send_reliable(
                            conn,
                            &Packet::FocusReject {
                                epoch,
                                current_controller,
                            },
                        )
                        .await;
                    }
                }
            }
            Packet::FocusAck { epoch, target_peer } => {
                if self.is_paused() {
                    warn!(?target_peer, "Ignoring FocusAck because node is paused -> revoking focus");
                    let _ = send_reliable(conn, &Packet::FocusRevoke { epoch, reason: 1 }).await;
                    self.fsm.lock().await.force_local();
                    self.hook_ctrl.set_suppressed(false);
                    return;
                }
                let granted = self.fsm.lock().await.on_focus_ack(target_peer, epoch);
                if granted {
                    info!(?target_peer, "Focus ack -> CONTROLLING");
                    if let Ok(mut g) = self.fast_controlled_by.write() {
                        *g = None;
                    }
                    if let Ok(mut g) = self.fast_controlling.write() {
                        *g = Some((target_peer, conn.clone()));
                    }
                    let _ = self.refresh_hook_mouse_scale().await;
                    self.injector.release_all_held();
                    self.hook_ctrl.set_suppressed(true);
                }
            }
            Packet::FocusReject { .. } | Packet::FocusRevoke { .. } => {
                info!("Focus revoked/rejected -> LOCAL");
                self.fsm.lock().await.force_local();
                self.clear_fast_focus_caches();
                self.hook_ctrl.set_suppressed(false);
                self.injector.release_all_held();
                if let Some(exit_edge) = self.last_exit_edge.lock().await.take() {
                    let ld = self.local_display.read().await;
                    let rects = self.local_rects.read().await;
                    let (rx, ry) = ld.entry_to_physical_for_displays(exit_edge, 0.5, &rects);
                    let (min_x, min_y, max_x, max_y) = ld.physical_bounds();
                    let (rx, ry) = match exit_edge {
                        ScreenEdge::Right => ((rx - 22).max(min_x), ry),
                        ScreenEdge::Left => ((rx + 23).min(max_x), ry),
                        ScreenEdge::Bottom => (rx, (ry - 22).max(min_y)),
                        ScreenEdge::Top => (rx, (ry + 23).min(max_y)),
                    };
                    drop(rects);
                    drop(ld);
                    self.injector.inject_mouse_abs(rx, ry);
                }
            }
            Packet::DisplayLayout {
                peer_id: _,
                logical_w,
                logical_h,
                physical_w,
                physical_h,
                displays,
            } => {
                if let Some(sess) = self.peers.write().await.get_mut(&remote_id) {
                    sess.logical_w = logical_w.max(1);
                    sess.logical_h = logical_h.max(1);
                    sess.physical_w = physical_w.max(1);
                    sess.physical_h = physical_h.max(1);
                    sess.displays = displays;
                }
                let _ = self.refresh_hook_mouse_scale().await;
            }
            Packet::Heartbeat { epoch, timestamp_us } => {
                let is_fast_controlled = self
                    .fast_controlled_by
                    .read()
                    .map(|g| *g == Some(remote_id))
                    .unwrap_or(false);
                if is_fast_controlled {
                    self.last_controlled_activity_ns
                        .store(self.now_ns(), Ordering::Relaxed);
                    let ack = Packet::Heartbeat {
                        epoch,
                        timestamp_us,
                    };
                    let _ = conn.send_datagram(ack.to_bytes());
                } else {
                    self.fsm
                        .lock()
                        .await
                        .refresh_controlling_ack(remote_id, Instant::now());
                }
            }
            Packet::MouseMove { dx, dy, .. } => {
                if self.is_paused() {
                    return;
                }
                let active = self
                    .fast_controlled_by
                    .read()
                    .map(|g| *g == Some(remote_id))
                    .unwrap_or(false);
                if active {
                    self.last_controlled_activity_ns
                        .store(self.now_ns(), Ordering::Relaxed);
                    if !self.injector.is_desktop_interactive() {
                        warn!("Desktop locked/non-interactive during MouseMove -> revoking focus");
                        self.revoke_focus(2).await;
                        return;
                    }
                    let prev_pos = self.injector.cursor_pos();
                    self.injector.inject_mouse_move(dx as i32, dy as i32);
                    if let Some((cx, cy)) = self.injector.cursor_pos() {
                        let return_overshoot_threshold =
                            self.return_overshoot_px.load(Ordering::Relaxed);
                        let prev = prev_pos.unwrap_or((cx, cy));
                        let mut should_return = false;
                        if let (Ok(geom_guard), Ok(mut entry_guard)) =
                            (self.fast_local_geometry.read(), self.controlled_entry.lock())
                        {
                            let (bounds, ref rects) = *geom_guard;
                            if let Some((entry_edge, left_zone, overshoot)) = entry_guard.as_mut() {
                                if !*left_zone {
                                    *left_zone =
                                        has_left_entry_zone(cx, cy, *entry_edge, bounds, rects);
                                } else {
                                    let (excess_opt, away) = evaluate_return_edge_push(
                                        cx,
                                        cy,
                                        prev,
                                        dx as i32,
                                        dy as i32,
                                        *entry_edge,
                                        bounds,
                                        rects,
                                    );
                                    if let Some(excess) = excess_opt {
                                        *overshoot += excess;
                                    } else if away {
                                        *overshoot = 0;
                                    }
                                    should_return = *overshoot >= return_overshoot_threshold;
                                }
                                if should_return {
                                    *entry_guard = None;
                                }
                            }
                        }
                        if should_return {
                            info!(?remote_id, "Cursor hit return edge -> auto-returning focus to controller");
                            let epoch = {
                                let mut fsm = self.fsm.lock().await;
                                let ep = fsm.epoch;
                                fsm.force_local();
                                ep
                            };
                            self.clear_fast_focus_caches();
                            self.injector.release_all_held();
                            let _ = send_reliable(conn, &Packet::FocusRevoke { epoch, reason: 0 }).await;
                        }
                    }
                }
            }
            Packet::MouseButton {
                button, pressed, ..
            } => {
                if self.is_paused() {
                    return;
                }
                let active = self
                    .fast_controlled_by
                    .read()
                    .map(|g| *g == Some(remote_id))
                    .unwrap_or(false);
                if active {
                    self.last_controlled_activity_ns
                        .store(self.now_ns(), Ordering::Relaxed);
                    self.injector.inject_mouse_button(button, pressed);
                }
            }
            Packet::MouseScroll { dx, dy, .. } => {
                if self.is_paused() {
                    return;
                }
                let active = self
                    .fast_controlled_by
                    .read()
                    .map(|g| *g == Some(remote_id))
                    .unwrap_or(false);
                if active {
                    self.last_controlled_activity_ns
                        .store(self.now_ns(), Ordering::Relaxed);
                    self.injector.inject_mouse_scroll(dx as i32, dy as i32);
                }
            }
            Packet::KeyEvent {
                hid_usage, pressed, ..
            } => {
                if self.is_paused() {
                    return;
                }
                let active = self
                    .fast_controlled_by
                    .read()
                    .map(|g| *g == Some(remote_id))
                    .unwrap_or(false);
                if active {
                    self.last_controlled_activity_ns
                        .store(self.now_ns(), Ordering::Relaxed);
                    self.injector.inject_key(hid_usage, pressed);
                }
            }
            Packet::ClipboardText { text, .. } => {
                if self.is_paused() {
                    return;
                }
                let payload = ClipboardPayload::Text(text.clone());
                let apply = {
                    let mut guard = self.clipboard_guard.lock().await;
                    guard.on_remote_receive(remote_id, &payload)
                };
                if apply {
                    if let Some(cp) = self.clipboard_provider.clone() {
                        let _ = tokio::task::spawn_blocking(move || {
                            cp.set_text(&text);
                        })
                        .await;
                    }
                }
            }
            Packet::ClipboardFilesStaged { root_names, .. } => {
                if self.is_paused() {
                    return;
                }
                let mut staged_paths = Vec::new();
                let mut offer_items = Vec::new();
                let base = Self::staging_dir();
                for name in root_names {
                    if let Ok(clean) = sanitize_rel_path(&name) {
                        let p = base.join(clean);
                        let is_dir = p.is_dir();
                        let size = if is_dir {
                            0
                        } else {
                            std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0)
                        };
                        offer_items.push(p2pkm_engine::FileOfferItem {
                            name,
                            size,
                            is_dir,
                        });
                        staged_paths.push(p);
                    }
                }
                let payload = ClipboardPayload::FileOffer(offer_items);
                let apply = {
                    let mut guard = self.clipboard_guard.lock().await;
                    guard.on_remote_receive(remote_id, &payload)
                };
                if apply && !staged_paths.is_empty() {
                    info!(count = staged_paths.len(), paths = ?staged_paths, "Staged remote files into OS clipboard");
                    if let Some(cp) = self.clipboard_provider.clone() {
                        let _ = tokio::task::spawn_blocking(move || {
                            cp.set_files(&staged_paths);
                        })
                        .await;
                    }
                }
            }
            Packet::Hello { .. } => {}
        }
    }
}

fn collect_files_recursive(
    path: &std::path::Path,
    rel_prefix: &str,
    out: &mut Vec<(String, std::path::PathBuf)>,
) {
    if path.is_file() {
        out.push((rel_prefix.replace('\\', "/"), path.to_path_buf()));
    } else if path.is_dir() {
        if let Ok(entries) = std::fs::read_dir(path) {
            for entry in entries.flatten() {
                let ep = entry.path();
                if let Some(name) = ep.file_name().and_then(|n| n.to_str()) {
                    let child_rel = format!("{rel_prefix}/{name}");
                    collect_files_recursive(&ep, &child_rel, out);
                }
            }
        }
    }
}

async fn send_reliable(conn: &Connection, pkt: &Packet) -> Result<(), NetError> {
    send_reliable_with_timeout(conn, pkt, Duration::from_millis(400)).await
}

async fn send_reliable_with_timeout(
    conn: &Connection,
    pkt: &Packet,
    timeout: Duration,
) -> Result<(), NetError> {
    let bytes = pkt.to_bytes();
    let priority = if bytes.len() <= 256 { 100 } else { 10 };
    tokio::time::timeout(timeout, async {
        let mut send = conn
            .open_uni()
            .await
            .map_err(|e| NetError::Connection(e.to_string()))?;
        let _ = send.set_priority(priority);
        send.write_all(&bytes)
            .await
            .map_err(|e| NetError::Connection(e.to_string()))?;
        send.finish()
            .map_err(|e| NetError::Connection(e.to_string()))?;
        Ok(())
    })
    .await
    .map_err(|_| NetError::Connection("send_reliable timed out".into()))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use p2pkm_hal::MockInputHal;
    use p2pkm_proto::MouseButton;

    #[tokio::test]
    async fn mesh_nodes_transfer_focus_and_stream_input_over_quic() {
        let peer_a = [0xAAu8; 16];
        let peer_b = [0xBBu8; 16];

        let ctrl_a = HookControl::new();
        let inj_a = MockInputHal::new();
        let ctrl_b = HookControl::new();
        let inj_b = MockInputHal::new();

        let node_a = MeshNode::bind(
            "127.0.0.1:0".parse().unwrap(),
            peer_a,
            OsKind::Windows,
            "NODE-A".into(),
            ctrl_a.clone(),
            inj_a,
        )
        .await
        .unwrap();

        let node_b = MeshNode::bind(
            "127.0.0.1:0".parse().unwrap(),
            peer_b,
            OsKind::MacOS,
            "NODE-B".into(),
            ctrl_b.clone(),
            inj_b.clone(),
        )
        .await
        .unwrap();

        let connected_id = node_a.connect_peer(node_b.local_addr()).await.unwrap();
        assert_eq!(connected_id, peer_b);

        // Give accept loop a moment to register peer_a on node_b
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(node_b.connected_peers().await, vec![peer_a]);

        // Node A requests focus on Node B
        node_a
            .request_focus(peer_b, ScreenEdge::Left, 0.5)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        assert!(matches!(
            node_a.focus_state().await,
            FocusState::Controlling { target_peer, .. } if target_peer == peer_b
        ));
        assert!(ctrl_a.is_suppressed());
        assert!(matches!(
            node_b.focus_state().await,
            FocusState::Controlled { controller_peer, .. } if controller_peer == peer_a
        ));

        // Stream MouseMove (datagram) + KeyEvent + MouseButton (reliable stream)
        node_a
            .send_input_event(RawInputEvent::MouseMove {
                dx: 12,
                dy: -8,
                abs_x: 0,
                abs_y: 0,
            })
            .await;
        node_a
            .send_input_event(RawInputEvent::Key {
                hid_usage: 0x04,
                pressed: true,
            })
            .await;
        node_a
            .send_input_event(RawInputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            })
            .await;

        tokio::time::sleep(Duration::from_millis(50)).await;
        let received = inj_b.take_events();
        assert!(
            received.contains(&RawInputEvent::MouseMove {
                dx: 12,
                dy: -8,
                abs_x: 0,
                abs_y: 0,
            }),
            "MouseMove datagram must arrive on Node B: {received:?}"
        );
        assert!(received.contains(&RawInputEvent::Key {
            hid_usage: 0x04,
            pressed: true,
        }));
        assert!(received.contains(&RawInputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        }));

        // Revoke focus -> Node B releases held keys & returns to Local
        node_a.revoke_focus(0).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(node_a.focus_state().await, FocusState::Local);
        assert_eq!(node_b.focus_state().await, FocusState::Local);
        assert!(!ctrl_a.is_suppressed());
        assert_eq!(*inj_b.release_all_count.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn cross_os_key_mapping_and_entry_warp_over_quic() {
        use p2pkm_hal::MockClipboard;
        let peer_a = [0x11u8; 16];
        let peer_b = [0x22u8; 16];

        let disp_a = PeerDisplayNode {
            peer_id: peer_a,
            hostname: "WIN".into(),
            canvas_x: 0.0,
            canvas_y: 0.0,
            logical_w: 1920.0,
            logical_h: 1080.0,
            physical_w: 1920,
            physical_h: 1080,
            scale_factor: 1.0,
            origin_x: 0,
            origin_y: 0,
        };
        let disp_b = PeerDisplayNode {
            peer_id: peer_b,
            hostname: "MAC".into(),
            canvas_x: 1920.0,
            canvas_y: 0.0,
            logical_w: 1512.0,
            logical_h: 982.0,
            physical_w: 1512,
            physical_h: 982,
            scale_factor: 1.0,
            origin_x: 0,
            origin_y: 0,
        };

        let inj_b = MockInputHal::new();
        let clip_b = MockClipboard::new();

        let node_a = MeshNode::bind_with_options(
            "127.0.0.1:0".parse().unwrap(),
            peer_a,
            OsKind::Windows,
            "WIN".into(),
            disp_a,
            KeyMapMode::SmartErgonomic,
            HookControl::new(),
            MockInputHal::new(),
            Some(MockClipboard::new()),
        )
        .await
        .unwrap();

        let node_b = MeshNode::bind_with_options(
            "127.0.0.1:0".parse().unwrap(),
            peer_b,
            OsKind::MacOS,
            "MAC".into(),
            disp_b,
            KeyMapMode::SmartErgonomic,
            HookControl::new(),
            inj_b.clone(),
            Some(clip_b.clone()),
        )
        .await
        .unwrap();

        node_a.connect_peer(node_b.local_addr()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Focus transfer at 50% height -> Node B should warp cursor to (1, 490)
        node_a
            .request_focus(peer_b, ScreenEdge::Left, 0.5)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Send Windows L-Ctrl (0xE0) -> Node B (macOS) should inject L-Cmd (0xE3)
        node_a
            .send_input_event(RawInputEvent::Key {
                hid_usage: 0xE0,
                pressed: true,
            })
            .await;

        // Clipboard sync test
        node_a.broadcast_clipboard_text("P2P Clipboard Sync").await;
        tokio::time::sleep(Duration::from_millis(50)).await;

        let evs = inj_b.take_events();
        assert!(evs.contains(&RawInputEvent::MouseMove {
            dx: 0,
            dy: 0,
            abs_x: 1,
            abs_y: 490,
        }));
        assert!(evs.contains(&RawInputEvent::Key {
            hid_usage: 0xE3,
            pressed: true,
        }));
        assert_eq!(clip_b.get_text().as_deref(), Some("P2P Clipboard Sync"));
    }

    #[tokio::test]
    async fn chunked_file_transfer_over_quic_stream() {
        let peer_a = [0x33u8; 16];
        let peer_b = [0x44u8; 16];

        let node_a = MeshNode::bind(
            "127.0.0.1:0".parse().unwrap(),
            peer_a,
            OsKind::Windows,
            "WIN".into(),
            HookControl::new(),
            MockInputHal::new(),
        )
        .await
        .unwrap();

        let node_b = MeshNode::bind(
            "127.0.0.1:0".parse().unwrap(),
            peer_b,
            OsKind::MacOS,
            "MAC".into(),
            HookControl::new(),
            MockInputHal::new(),
        )
        .await
        .unwrap();

        node_a.connect_peer(node_b.local_addr()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        let payload = vec![0x7Au8; 600 * 1024]; // 600 KB -> multiple 256KB chunks
        let sent_hash = node_a
            .send_file(peer_b, "docs/design.bin", &payload)
            .await
            .expect("chunked file transfer must succeed");
        assert_eq!(sent_hash, *blake3::hash(&payload).as_bytes());

        // Path traversal must be rejected by receiver
        assert!(node_a
            .send_file(peer_b, "../evil.txt", b"bad")
            .await
            .is_err());

        let files = node_b.take_received_files().await;
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].0, std::path::Path::new("docs").join("design.bin").to_string_lossy());
        assert_eq!(files[0].1, payload);
    }

    #[tokio::test]
    async fn bidirectional_return_edge_crossing_over_quic() {
        let peer_a = [0x55u8; 16];
        let peer_b = [0x66u8; 16];
        let ctrl_a = HookControl::new();

        let node_a = MeshNode::bind(
            "127.0.0.1:0".parse().unwrap(),
            peer_a,
            OsKind::Windows,
            "WIN".into(),
            ctrl_a.clone(),
            MockInputHal::new(),
        )
        .await
        .unwrap();

        let node_b = MeshNode::bind(
            "127.0.0.1:0".parse().unwrap(),
            peer_b,
            OsKind::MacOS,
            "MAC".into(),
            HookControl::new(),
            MockInputHal::new(),
        )
        .await
        .unwrap();

        node_a.connect_peer(node_b.local_addr()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        // 1. Enter Node B's Left edge
        node_a
            .request_focus(peer_b, ScreenEdge::Left, 0.5)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(ctrl_a.is_suppressed());

        // 2. Move right (+60px) so Node B leaves the 24px entry zone
        node_a
            .send_input_event(RawInputEvent::MouseMove {
                dx: 60,
                dy: 0,
                abs_x: 0,
                abs_y: 0,
            })
            .await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(ctrl_a.is_suppressed());

        // 3. Move left (-70px) to hit x=0 (only 9px overshoot < 100px default -> stays on B)
        node_a
            .send_input_event(RawInputEvent::MouseMove {
                dx: -70,
                dy: 0,
                abs_x: 0,
                abs_y: 0,
            })
            .await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(ctrl_a.is_suppressed());

        // 4. Push further negative past 0 (-100px) -> exceeds 100px overshoot -> auto-return to Node A!
        node_a
            .send_input_event(RawInputEvent::MouseMove {
                dx: -100,
                dy: 0,
                abs_x: 0,
                abs_y: 0,
            })
            .await;
        tokio::time::sleep(Duration::from_millis(80)).await;

        assert_eq!(node_b.focus_state().await, FocusState::Local);
        assert_eq!(node_a.focus_state().await, FocusState::Local);
        assert!(!ctrl_a.is_suppressed());
    }

    #[tokio::test]
    async fn auto_reconnects_after_connection_drop() {
        let peer_a = [0x77u8; 16];
        let peer_b = [0x88u8; 16];

        let node_a = MeshNode::bind(
            "127.0.0.1:0".parse().unwrap(),
            peer_a,
            OsKind::Windows,
            "WIN".into(),
            HookControl::new(),
            MockInputHal::new(),
        )
        .await
        .unwrap();

        let node_b = MeshNode::bind(
            "127.0.0.1:0".parse().unwrap(),
            peer_b,
            OsKind::MacOS,
            "MAC".into(),
            HookControl::new(),
            MockInputHal::new(),
        )
        .await
        .unwrap();

        node_a.connect_peer(node_b.local_addr()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(node_a.connected_peers().await, vec![peer_b]);

        // Simulate abrupt connection drop / sleep
        node_a.close_all_connections().await;
        assert!(node_a.connected_peers().await.is_empty());

        // Watchdog runs every 2s -> should auto-reconnect within 3s
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert_eq!(node_a.connected_peers().await, vec![peer_b]);
    }

    #[tokio::test]
    async fn controller_reclaims_local_control_when_target_dies() {
        let peer_a = [0x91u8; 16];
        let peer_b = [0x92u8; 16];
        let ctrl_a = HookControl::new();

        let node_a = MeshNode::bind(
            "127.0.0.1:0".parse().unwrap(),
            peer_a,
            OsKind::Windows,
            "WIN".into(),
            ctrl_a.clone(),
            MockInputHal::new(),
        )
        .await
        .unwrap();

        let node_b = MeshNode::bind(
            "127.0.0.1:0".parse().unwrap(),
            peer_b,
            OsKind::MacOS,
            "MAC".into(),
            HookControl::new(),
            MockInputHal::new(),
        )
        .await
        .unwrap();

        node_a.connect_peer(node_b.local_addr()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        node_a
            .request_focus(peer_b, ScreenEdge::Left, 0.5)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(ctrl_a.is_suppressed());

        // Simulate client (Node B) dying / hanging abruptly without sending FocusRevoke
        node_b.close_all_connections().await;
        node_b.endpoint.close(0u32.into(), b"crash");

        // Controller (Node A) must reclaim local control within ~1s (< 800ms lease + tick)
        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert_eq!(node_a.focus_state().await, FocusState::Local);
        assert!(!ctrl_a.is_suppressed());
    }

    #[tokio::test]
    async fn copied_files_and_folders_sync_to_target_clipboard_over_quic() {
        use p2pkm_hal::MockClipboard;
        let peer_a = [0x93u8; 16];
        let peer_b = [0x94u8; 16];

        let clip_b = MockClipboard::new();
        let node_a = MeshNode::bind(
            "127.0.0.1:0".parse().unwrap(),
            peer_a,
            OsKind::Windows,
            "WIN".into(),
            HookControl::new(),
            MockInputHal::new(),
        )
        .await
        .unwrap();

        let disp_b = PeerDisplayNode {
            peer_id: peer_b,
            hostname: "MAC".into(),
            canvas_x: 0.0,
            canvas_y: 0.0,
            logical_w: 1512.0,
            logical_h: 982.0,
            physical_w: 1512,
            physical_h: 982,
            scale_factor: 1.0,
            origin_x: 0,
            origin_y: 0,
        };
        let node_b = MeshNode::bind_with_options(
            "127.0.0.1:0".parse().unwrap(),
            peer_b,
            OsKind::MacOS,
            "MAC".into(),
            disp_b,
            KeyMapMode::AltCmdSwap,
            HookControl::new(),
            MockInputHal::new(),
            Some(clip_b.clone()),
        )
        .await
        .unwrap();

        node_a.connect_peer(node_b.local_addr()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Create a temporary source folder with a nested file
        let src_root = std::env::temp_dir().join("p2pkm_test_src_folder");
        let _ = std::fs::remove_dir_all(&src_root);
        std::fs::create_dir_all(src_root.join("sub")).unwrap();
        std::fs::write(src_root.join("sub").join("hello.txt"), b"hello cross-os!").unwrap();

        node_a.broadcast_copied_paths(&[src_root.clone()]).await;
        tokio::time::sleep(Duration::from_millis(100)).await;

        let staged = clip_b.get_files().expect("target clipboard must have staged folder");
        assert_eq!(staged.len(), 1);
        let nested = staged[0].join("sub").join("hello.txt");
        assert_eq!(std::fs::read(&nested).unwrap(), b"hello cross-os!");

        let _ = std::fs::remove_dir_all(&src_root);
    }

    #[tokio::test]
    async fn locked_desktop_rejects_focus_and_revokes_mid_session() {
        let peer_mac = [0xAAu8; 16];
        let peer_win = [0xBBu8; 16];
        let ctrl_mac = HookControl::new();
        let inj_mac = MockInputHal::new();
        let ctrl_win = HookControl::new();
        let inj_win = MockInputHal::new();

        let mac = MeshNode::bind(
            "127.0.0.1:0".parse().unwrap(),
            peer_mac,
            OsKind::MacOS,
            "MAC".into(),
            ctrl_mac.clone(),
            inj_mac,
        )
        .await
        .unwrap();
        let win = MeshNode::bind(
            "127.0.0.1:0".parse().unwrap(),
            peer_win,
            OsKind::Windows,
            "WIN".into(),
            ctrl_win,
            inj_win.clone(),
        )
        .await
        .unwrap();

        mac.connect_peer(win.local_addr()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        // 1. Windows is already on Lock Screen -> FocusRequest from Mac must be rejected immediately
        inj_win.desktop_interactive.store(false, Ordering::Relaxed);
        mac.request_focus(peer_win, ScreenEdge::Left, 0.5)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(mac.focus_state().await, FocusState::Local);
        assert_eq!(win.focus_state().await, FocusState::Local);
        assert!(!ctrl_mac.is_suppressed());

        // 2. Windows unlocks -> Mac takes control -> Windows locks mid-session -> Mac must auto-recover to Local
        inj_win.desktop_interactive.store(true, Ordering::Relaxed);
        mac.request_focus(peer_win, ScreenEdge::Left, 0.5)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(matches!(mac.focus_state().await, FocusState::Controlling { .. }));
        assert!(ctrl_mac.is_suppressed());

        // Simulate Win+L Lock Screen mid-session
        inj_win.desktop_interactive.store(false, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(win.focus_state().await, FocusState::Local);
        assert_eq!(mac.focus_state().await, FocusState::Local);
        assert!(!ctrl_mac.is_suppressed());
    }

    async fn make_connected_clip_pair(
        tag: u8,
    ) -> (
        Arc<MeshNode>,
        Arc<p2pkm_hal::MockClipboard>,
        Arc<MeshNode>,
        Arc<p2pkm_hal::MockClipboard>,
    ) {
        use p2pkm_hal::MockClipboard;
        let peer_mac = [tag; 16];
        let peer_win = [tag.wrapping_add(1); 16];
        let clip_mac = MockClipboard::new();
        let clip_win = MockClipboard::new();

        let disp_mac = PeerDisplayNode {
            peer_id: peer_mac,
            hostname: "MAC".into(),
            canvas_x: 0.0,
            canvas_y: 0.0,
            logical_w: 1512.0,
            logical_h: 982.0,
            physical_w: 1512,
            physical_h: 982,
            scale_factor: 1.0,
            origin_x: 0,
            origin_y: 0,
        };
        let disp_win = PeerDisplayNode {
            peer_id: peer_win,
            hostname: "WIN".into(),
            canvas_x: 1512.0,
            canvas_y: 0.0,
            logical_w: 1920.0,
            logical_h: 1080.0,
            physical_w: 1920,
            physical_h: 1080,
            scale_factor: 1.0,
            origin_x: 0,
            origin_y: 0,
        };

        let mac = MeshNode::bind_with_options(
            "127.0.0.1:0".parse().unwrap(),
            peer_mac,
            OsKind::MacOS,
            "MAC".into(),
            disp_mac,
            KeyMapMode::AltCmdSwap,
            HookControl::new(),
            MockInputHal::new(),
            Some(clip_mac.clone()),
        )
        .await
        .unwrap();

        let win = MeshNode::bind_with_options(
            "127.0.0.1:0".parse().unwrap(),
            peer_win,
            OsKind::Windows,
            "WIN".into(),
            disp_win,
            KeyMapMode::AltCmdSwap,
            HookControl::new(),
            MockInputHal::new(),
            Some(clip_win.clone()),
        )
        .await
        .unwrap();

        mac.connect_peer(win.local_addr()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
        (mac, clip_mac, win, clip_win)
    }

    #[tokio::test]
    async fn bidirectional_multi_turn_file_copy_and_echo_suppression() {
        let (mac, clip_mac, win, clip_win) = make_connected_clip_pair(0xB1).await;

        let tmp = std::env::temp_dir().join("p2pkm_test_bidir_files");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let m1 = tmp.join("m1_from_mac.json");
        let w1 = tmp.join("w1_from_win.txt");
        let m2 = tmp.join("m2_from_mac.bin");
        let w2 = tmp.join("w2_from_win.txt");
        std::fs::write(&m1, b"{\"from\":\"mac1\"}").unwrap();
        std::fs::write(&w1, b"hello from windows 1").unwrap();
        std::fs::write(&m2, vec![0xABu8; 300_000]).unwrap();
        std::fs::write(&w2, b"hello from windows 2").unwrap();

        // Turn 1: Mac -> Win (m1)
        mac.broadcast_copied_paths(&[m1.clone()]).await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        let win_staged = clip_win.get_files().expect("Win must receive m1");
        assert_eq!(win_staged[0].file_name().unwrap(), "m1_from_mac.json");
        assert_eq!(std::fs::read(&win_staged[0]).unwrap(), b"{\"from\":\"mac1\"}");

        // Simulate Windows OS firing 2 duplicate echo notifications for m1 -> must NOT bounce to Mac!
        win.broadcast_copied_paths(&win_staged).await;
        win.broadcast_copied_paths(&win_staged).await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(clip_mac.get_files().is_none(), "Echo from Win must not overwrite Mac");

        // Turn 2: Win -> Mac (w1) — the exact failing user scenario!
        win.broadcast_copied_paths(&[w1.clone()]).await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        let mac_staged = clip_mac.get_files().expect("Mac must receive w1");
        assert_eq!(mac_staged[0].file_name().unwrap(), "w1_from_win.txt");
        assert_eq!(std::fs::read(&mac_staged[0]).unwrap(), b"hello from windows 1");

        // Simulate Mac OS echo for w1 -> must NOT bounce back to Win!
        mac.broadcast_copied_paths(&mac_staged).await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(
            clip_win.get_files().unwrap()[0].file_name().unwrap(),
            "m1_from_mac.json"
        );

        // Turn 3: Mac -> Win (m2, multi-chunk > 256KB)
        mac.broadcast_copied_paths(&[m2.clone()]).await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        let win_staged2 = clip_win.get_files().expect("Win must receive m2");
        assert_eq!(win_staged2[0].file_name().unwrap(), "m2_from_mac.bin");
        assert_eq!(std::fs::read(&win_staged2[0]).unwrap().len(), 300_000);

        // Turn 4: Win -> Mac (w2)
        win.broadcast_copied_paths(&[w2.clone()]).await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        let mac_staged2 = clip_mac.get_files().expect("Mac must receive w2");
        assert_eq!(mac_staged2[0].file_name().unwrap(), "w2_from_win.txt");
        assert_eq!(std::fs::read(&mac_staged2[0]).unwrap(), b"hello from windows 2");

        // Turn 5: Mac explicitly re-copies original m1 AGAIN -> Win MUST receive m1 again!
        mac.broadcast_copied_paths(&[m1.clone()]).await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        let win_staged3 = clip_win.get_files().expect("Win must receive re-copied m1");
        assert_eq!(win_staged3[0].file_name().unwrap(), "m1_from_mac.json");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn mixed_files_long_text_and_folders_ping_pong() {
        let (mac, clip_mac, win, clip_win) = make_connected_clip_pair(0xC1).await;

        let tmp = std::env::temp_dir().join("p2pkm_test_mixed_pingpong");
        let _ = std::fs::remove_dir_all(&tmp);
        let folder = tmp.join("pkg_mix");
        std::fs::create_dir_all(folder.join("nested")).unwrap();
        std::fs::write(folder.join("nested").join("a.txt"), b"folder content").unwrap();
        let f_mac = tmp.join("after_text_mac.txt");
        let f_win = tmp.join("after_file_win.txt");
        std::fs::write(&f_mac, b"mac after text").unwrap();
        std::fs::write(&f_win, b"win after file").unwrap();

        // 1. Mac copies folder -> Win
        mac.broadcast_copied_paths(&[folder.clone()]).await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        let win_dir = clip_win.get_files().unwrap();
        assert_eq!(win_dir[0].file_name().unwrap(), "pkg_mix");
        assert_eq!(
            std::fs::read(win_dir[0].join("nested").join("a.txt")).unwrap(),
            b"folder content"
        );

        // 2. Win copies 128KB Vietnamese UTF-8 text -> Mac
        let long_text = "Xin chào P2P Remote! ".repeat(5000);
        win.broadcast_clipboard_text(&long_text).await;
        for _ in 0..30 {
            if clip_mac.get_text().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(clip_mac.get_text().as_deref(), Some(long_text.as_str()));

        // 3. Mac copies file -> Win
        mac.broadcast_copied_paths(&[f_mac]).await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(
            clip_win.get_files().unwrap()[0].file_name().unwrap(),
            "after_text_mac.txt"
        );

        // 4. Win copies file -> Mac
        win.broadcast_copied_paths(&[f_win]).await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(
            clip_mac.get_files().unwrap()[0].file_name().unwrap(),
            "after_file_win.txt"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn copy_while_disconnected_does_not_poison_retry_after_connect() {
        use p2pkm_hal::MockClipboard;
        let peer_win = [0xD1u8; 16];
        let peer_mac = [0xD2u8; 16];
        let clip_mac = MockClipboard::new();

        let win = MeshNode::bind(
            "127.0.0.1:0".parse().unwrap(),
            peer_win,
            OsKind::Windows,
            "WIN".into(),
            HookControl::new(),
            MockInputHal::new(),
        )
        .await
        .unwrap();

        let tmp = std::env::temp_dir().join("p2pkm_test_offline_retry");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let f = tmp.join("offline_retry.txt");
        std::fs::write(&f, b"retry works!").unwrap();

        // Copy while disconnected (0 peers)
        win.broadcast_copied_paths(&[f.clone()]).await;

        // Now bring Mac online and connect
        let disp_mac = PeerDisplayNode {
            peer_id: peer_mac,
            hostname: "MAC".into(),
            canvas_x: 0.0,
            canvas_y: 0.0,
            logical_w: 1512.0,
            logical_h: 982.0,
            physical_w: 1512,
            physical_h: 982,
            scale_factor: 1.0,
            origin_x: 0,
            origin_y: 0,
        };
        let mac = MeshNode::bind_with_options(
            "127.0.0.1:0".parse().unwrap(),
            peer_mac,
            OsKind::MacOS,
            "MAC".into(),
            disp_mac,
            KeyMapMode::AltCmdSwap,
            HookControl::new(),
            MockInputHal::new(),
            Some(clip_mac.clone()),
        )
        .await
        .unwrap();

        win.connect_peer(mac.local_addr()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;

        // Re-copy the exact same file -> MUST now deliver to Mac!
        win.broadcast_copied_paths(&[f]).await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        let staged = clip_mac.get_files().expect("Mac must receive retried file");
        assert_eq!(staged[0].file_name().unwrap(), "offline_retry.txt");
        assert_eq!(std::fs::read(&staged[0]).unwrap(), b"retry works!");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn overwrite_same_filename_with_updated_content() {
        let (mac, _clip_mac, _win, clip_win) = make_connected_clip_pair(0xE1).await;

        let tmp = std::env::temp_dir().join("p2pkm_test_overwrite_same");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let report = tmp.join("report_overwrite.txt");

        std::fs::write(&report, b"version 1").unwrap();
        mac.broadcast_copied_paths(&[report.clone()]).await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        let s1 = clip_win.get_files().unwrap();
        assert_eq!(std::fs::read(&s1[0]).unwrap(), b"version 1");

        std::fs::write(&report, b"version 2 - updated content!").unwrap();
        mac.broadcast_copied_paths(&[report]).await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        let s2 = clip_win.get_files().unwrap();
        assert_eq!(std::fs::read(&s2[0]).unwrap(), b"version 2 - updated content!");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn paused_node_blocks_focus_and_clipboard_both_ways() {
        let (mac, clip_mac, win, clip_win) = make_connected_clip_pair(0xF1).await;

        // Pause Windows node
        win.set_paused(true);

        // 1. Outgoing focus from paused Windows -> must be ignored
        win.request_focus(mac.peer_id, ScreenEdge::Left, 0.5)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(win.focus_state().await, FocusState::Local);
        assert_eq!(mac.focus_state().await, FocusState::Local);

        // 2. Incoming focus from Mac -> paused Windows must reject
        mac.request_focus(win.peer_id, ScreenEdge::Right, 0.5)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(win.focus_state().await, FocusState::Local);
        assert_eq!(mac.focus_state().await, FocusState::Local);

        // 3. Outgoing & incoming clipboard text -> both blocked while Windows is paused
        win.broadcast_clipboard_text("from-paused-win").await;
        mac.broadcast_clipboard_text("from-mac-to-paused-win").await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(clip_mac.get_text(), None);
        assert_eq!(clip_win.get_text(), None);

        // 4. Resume Windows -> focus and clipboard work normally again
        win.set_paused(false);
        mac.broadcast_clipboard_text("after-resume").await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(clip_win.get_text().as_deref(), Some("after-resume"));

        mac.request_focus(win.peer_id, ScreenEdge::Right, 0.5)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(matches!(win.focus_state().await, FocusState::Controlled { .. }));
        assert!(matches!(mac.focus_state().await, FocusState::Controlling { .. }));

        // 5. Pausing mid-session revokes active focus via watchdog
        win.set_paused(true);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(win.focus_state().await, FocusState::Local);
        assert_eq!(mac.focus_state().await, FocusState::Local);
    }

    #[tokio::test]
    async fn controller_keymap_takes_precedence_over_target_keymap() {
        let peer_win = [0xA1u8; 16];
        let peer_mac = [0xA2u8; 16];
        let disp_win = PeerDisplayNode {
            peer_id: peer_win,
            hostname: "WIN".into(),
            canvas_x: 0.0,
            canvas_y: 0.0,
            logical_w: 1920.0,
            logical_h: 1080.0,
            physical_w: 1920,
            physical_h: 1080,
            scale_factor: 1.0,
            origin_x: 0,
            origin_y: 0,
        };
        let disp_mac = PeerDisplayNode {
            peer_id: peer_mac,
            hostname: "MAC".into(),
            canvas_x: -1512.0,
            canvas_y: 0.0,
            logical_w: 1512.0,
            logical_h: 982.0,
            physical_w: 1512,
            physical_h: 982,
            scale_factor: 1.0,
            origin_x: 0,
            origin_y: 0,
        };
        let inj_mac = MockInputHal::new();

        // Windows controller chooses AltCmdSwap (Alt -> Cmd, Win -> Opt, Ctrl -> Ctrl),
        // while Mac target still has SmartErgonomic in its local config.
        let win = MeshNode::bind_with_options(
            "127.0.0.1:0".parse().unwrap(),
            peer_win,
            OsKind::Windows,
            "WIN".into(),
            disp_win,
            KeyMapMode::AltCmdSwap,
            HookControl::new(),
            MockInputHal::new(),
            None,
        )
        .await
        .unwrap();
        let mac = MeshNode::bind_with_options(
            "127.0.0.1:0".parse().unwrap(),
            peer_mac,
            OsKind::MacOS,
            "MAC".into(),
            disp_mac,
            KeyMapMode::SmartErgonomic,
            HookControl::new(),
            inj_mac.clone(),
            None,
        )
        .await
        .unwrap();

        win.connect_peer(mac.local_addr()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        win.request_focus(peer_mac, ScreenEdge::Right, 0.5)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Send L-Alt (0xE2), L-Ctrl (0xE0), L-Win (0xE3) from Windows
        for hid in [0xE2u16, 0xE0, 0xE3] {
            win.send_input_event(RawInputEvent::Key {
                hid_usage: hid,
                pressed: true,
            })
            .await;
        }
        tokio::time::sleep(Duration::from_millis(60)).await;

        let evs = inj_mac.take_events();
        // Alt -> Cmd (0xE3), Ctrl -> Control (0xE0), Win -> Option (0xE2)
        assert!(evs.contains(&RawInputEvent::Key {
            hid_usage: 0xE3,
            pressed: true,
        }));
        assert!(evs.contains(&RawInputEvent::Key {
            hid_usage: 0xE0,
            pressed: true,
        }));
        assert!(evs.contains(&RawInputEvent::Key {
            hid_usage: 0xE2,
            pressed: true,
        }));
    }

    #[tokio::test]
    async fn fast_mouse_streaming_with_concurrent_file_transfer_and_l_shape_dual_2k() {
        let peer_mac = [0xD1u8; 16];
        let peer_win = [0xD2u8; 16];
        let ctrl_mac = HookControl::new();
        let inj_win = Arc::new(LShapeMockHal::default());

        let disp_mac = PeerDisplayNode {
            peer_id: peer_mac,
            hostname: "MAC-RETINA".into(),
            canvas_x: 0.0,
            canvas_y: 0.0,
            logical_w: 1512.0,
            logical_h: 982.0,
            physical_w: 1512,
            physical_h: 982,
            scale_factor: 1.0,
            origin_x: 0,
            origin_y: 0,
        };
        let disp_win = PeerDisplayNode {
            peer_id: peer_win,
            hostname: "DAUVETTINY".into(),
            canvas_x: 1512.0,
            canvas_y: 0.0,
            logical_w: 4000.0,
            logical_h: 2560.0,
            physical_w: 4000,
            physical_h: 2560,
            scale_factor: 1.0,
            origin_x: 0,
            origin_y: -1111,
        };
        let win_rects = vec![
            RemoteDisplayRect {
                x: 0,
                y: 0,
                width: 2560,
                height: 1440,
                scale_factor_x100: 100,
                is_primary: true,
            },
            RemoteDisplayRect {
                x: 2560,
                y: -1111,
                width: 1440,
                height: 2560,
                scale_factor_x100: 100,
                is_primary: false,
            },
        ];

        let mac = MeshNode::bind_with_options(
            "127.0.0.1:0".parse().unwrap(),
            peer_mac,
            OsKind::MacOS,
            "MAC-RETINA".into(),
            disp_mac,
            KeyMapMode::AltCmdSwap,
            ctrl_mac.clone(),
            MockInputHal::new(),
            None,
        )
        .await
        .unwrap();
        mac.set_mouse_speed(1.0, true).await;

        let win = MeshNode::bind_with_options(
            "127.0.0.1:0".parse().unwrap(),
            peer_win,
            OsKind::Windows,
            "DAUVETTINY".into(),
            disp_win.clone(),
            KeyMapMode::AltCmdSwap,
            HookControl::new(),
            inj_win.clone(),
            None,
        )
        .await
        .unwrap();
        win.update_local_display(disp_win, win_rects.clone()).await;

        mac.connect_peer(win.local_addr()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;

        // Adaptive mouse scale must automatically detect dual-2K 4000x2560 (~1.88x)
        let eff_scale = mac.current_effective_mouse_scale();
        assert!(
            eff_scale > 1.80 && eff_scale < 1.96,
            "expected ~1.88x effective scale on HookControl, got {eff_scale}"
        );

        // Request focus at 30% -> must warp into Monitor #0 (y >= 0), NOT negative void y = -343!
        mac.request_focus(peer_win, ScreenEdge::Left, 0.3)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
        let entry_pos = inj_win.cursor_pos().unwrap();
        assert_eq!(entry_pos.0, 1);
        assert!(
            entry_pos.1 >= 0 && entry_pos.1 < 1440,
            "entry y must land inside Monitor #0, got {entry_pos:?}"
        );

        // Stream fast synchronous mouse moves concurrently with a 1MB file transfer
        let mac_file = Arc::clone(&mac);
        let file_task = tokio::spawn(async move {
            let big = vec![0x5Au8; 1024 * 1024];
            mac_file.send_file(peer_win, "big.bin", &big).await.unwrap();
        });
        for _ in 0..50 {
            assert!(mac.send_mouse_move_fast(55, -25));
        }
        assert!(mac.send_mouse_scroll_fast(0, 120));
        file_task.await.unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;

        // Cursor is now on Monitor #1 in upper portrait half (x >= 2560, y < 0).
        // Move to left bezel of Monitor #1 (x = 2560, y = -500) and push left 120px -> must auto-return to Mac!
        inj_win.inject_mouse_abs(2570, -500);
        assert!(mac.send_mouse_move_fast(-10, 0));
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(mac.send_mouse_move_fast(-120, 0));
        tokio::time::sleep(Duration::from_millis(80)).await;

        assert_eq!(win.focus_state().await, FocusState::Local);
        assert_eq!(mac.focus_state().await, FocusState::Local);
        assert!(!ctrl_mac.is_suppressed());
    }

    struct LShapeMockHal {
        pos: std::sync::Mutex<(i32, i32)>,
        rects: Vec<RemoteDisplayRect>,
    }

    impl Default for LShapeMockHal {
        fn default() -> Self {
            Self {
                pos: std::sync::Mutex::new((0, 0)),
                rects: vec![
                    RemoteDisplayRect {
                        x: 0,
                        y: 0,
                        width: 2560,
                        height: 1440,
                        scale_factor_x100: 100,
                        is_primary: true,
                    },
                    RemoteDisplayRect {
                        x: 2560,
                        y: -1111,
                        width: 1440,
                        height: 2560,
                        scale_factor_x100: 100,
                        is_primary: false,
                    },
                ],
            }
        }
    }

    impl InputInjector for LShapeMockHal {
        fn inject_mouse_move(&self, dx: i32, dy: i32) {
            let mut p = self.pos.lock().unwrap();
            *p = p2pkm_engine::clamp_point_to_rects(p.0 + dx, p.1 + dy, &self.rects);
        }
        fn inject_mouse_abs(&self, x: i32, y: i32) {
            *self.pos.lock().unwrap() = p2pkm_engine::clamp_point_to_rects(x, y, &self.rects);
        }
        fn cursor_pos(&self) -> Option<(i32, i32)> {
            Some(*self.pos.lock().unwrap())
        }
        fn inject_mouse_button(&self, _button: MouseButton, _pressed: bool) {}
        fn inject_mouse_scroll(&self, _dx: i32, _dy: i32) {}
        fn inject_key(&self, _hid_usage: u16, _pressed: bool) {}
        fn release_all_held(&self) {}
    }
}
