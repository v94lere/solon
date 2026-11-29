//! Machine à états du moteur : provisionnement, supervision, arrêt, récupération.
//!
//! Voir ARCHITECTURE.md §7.1. Toutes les transitions passent par [`Engine::set`] qui publie un
//! [`EngineSnapshot`] aux abonnés (l'application affiche la progression sans polling).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use solon_core::ipc::{EngineSnapshot, EngineState, ProvisionStep, ServiceEvent, Settings};
use solon_core::protocol::{AgentEvent, Command, HealthReport, PROTOCOL_VERSION};
use solon_core::vm::{DiskAttachment, NetworkAdapterConfig, VmConfig};
use solon_core::{ErrorCode, Result, SolonError};
use solon_vm_hcs::{HcsEventKind, HcsVm};
use tokio::sync::{Mutex, broadcast, watch};
use tokio::task::JoinHandle;
use windows::core::GUID;

use crate::agent_client::{AgentClient, AgentEvents};
use crate::network::{self, GuestNetwork};
use crate::paths::{Paths, ResolvedImage};
use crate::ports::PortRelays;
use crate::settings::{self, PersistedState};

pub const CONSOLE_PIPE: &str = r"\\.\pipe\solon-console";

#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub paths: Paths,
    /// Dossier contenant `manifest.json`, `vmlinuz`, `initrd.img`, `rootfs.vhd`.
    pub image_dir: PathBuf,
    pub settings: Settings,
}

struct Running {
    vm: Arc<HcsVm>,
    guid: GUID,
    agent: Arc<AgentClient>,
    network: GuestNetwork,
    tasks: Vec<JoinHandle<()>>,
    ports: PortRelays,
    /// Lecteurs Windows partagés vers la machine, par lettre.
    shares: std::collections::HashMap<String, solon_core::vm::HostShare>,
}

struct Inner {
    cfg: EngineConfig,
    snapshot: watch::Sender<EngineSnapshot>,
    events: broadcast::Sender<ServiceEvent>,
    running: Mutex<Option<Running>>,
    /// Sérialise start/stop/restart.
    op: Mutex<()>,
    stopping: std::sync::atomic::AtomicBool,
    /// Lecteurs partagés d'une machine en cours de démarrage, avant que `running` existe.
    ///
    /// Le serveur de fichiers doit répondre **pendant** que dockerd démarre : un conteneur à
    /// relancer dont un dossier Windows est monté fait lire ce dossier à dockerd, qui attend
    /// alors le partage. Tant que le serveur n'était lancé qu'une fois dockerd prêt, chacun
    /// attendait l'autre et le démarrage échouait au bout de 90 s.
    attaching_shares: std::sync::Mutex<Option<Vec<String>>>,
    /// Domaines locaux `*.solon.local` → port hôte (partagé avec le mandataire HTTP).
    domains: crate::domains::SharedDomains,
    /// Réveil à la demande (pause des conteneurs inactifs, réveil à la connexion).
    sleeper: Arc<crate::sleep::Sleeper>,
    /// Derniers conteneurs en marche annoncés par l'agent : ce qu'il faudra relancer si `docker ps`
    /// ne répond plus au moment de l'arrêt.
    endpoints: Mutex<Vec<solon_core::protocol::ContainerEndpoint>>,
    /// Faits observés par les sondes eBPF. Survit aux redémarrages du moteur : l'historique
    /// affiché n'a pas à repartir de zéro parce que la machine a redémarré.
    trace: Arc<crate::trace::TraceHub>,
    /// Mandataires des domaines locaux (ports 80 et 443 de l'hôte), arrêtés et relancés selon ce
    /// que publient les conteneurs.
    proxies: Mutex<DomainProxies>,
}

/// Les deux mandataires des domaines locaux. Un conteneur qui publie le port 80 ou 443 passe
/// avant eux : la règle est « le conteneur gagne toujours », quel que soit l'ordre de démarrage.
/// Avant, c'était le premier arrivé qui gardait le port (ticket 13).
#[derive(Default)]
struct DomainProxies {
    http: Option<JoinHandle<()>>,
    https: Option<JoinHandle<()>>,
    ca: Option<Arc<crate::domains::LocalCa>>,
}

/// Vrai si un conteneur publie ce port TCP là où un mandataire des domaines locaux écoute.
fn container_publishes(bindings: &[solon_core::protocol::PortBinding], port: u16) -> bool {
    bindings.iter().any(|b| {
        b.protocol == "tcp"
            && b.host_port == port
            && matches!(b.host_ip.as_str(), "" | "0.0.0.0" | "127.0.0.1")
    })
}

#[derive(Clone)]
pub struct Engine {
    inner: Arc<Inner>,
}

impl Engine {
    pub fn new(cfg: EngineConfig) -> Self {
        let sleeper = crate::sleep::Sleeper::new(sleep_settings(&cfg.settings));
        let (snapshot, _) = watch::channel(EngineSnapshot {
            state: Some(EngineState::Stopped),
            ..Default::default()
        });
        let (events, _) = broadcast::channel(256);
        let trace = crate::trace::TraceHub::new();
        trace.set_body_projects(&cfg.settings.trace_bodies);
        Self {
            inner: Arc::new(Inner {
                cfg,
                snapshot,
                events,
                running: Mutex::new(None),
                op: Mutex::new(()),
                stopping: Default::default(),
                attaching_shares: Default::default(),
                domains: Default::default(),
                sleeper,
                endpoints: Mutex::new(Vec::new()),
                trace,
                proxies: Default::default(),
            }),
        }
    }

    pub fn snapshot(&self) -> EngineSnapshot {
        self.inner.snapshot.borrow().clone()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<ServiceEvent> {
        self.inner.events.subscribe()
    }

    pub fn trace(&self) -> Arc<crate::trace::TraceHub> {
        self.inner.trace.clone()
    }

    pub fn watch(&self) -> watch::Receiver<EngineSnapshot> {
        self.inner.snapshot.subscribe()
    }

    pub fn settings(&self) -> Settings {
        self.inner.cfg.settings.clone()
    }

    /// Réglages du réveil à la demande, appliqués immédiatement (sans redémarrer le moteur).
    pub async fn apply_sleep_settings(&self, settings: &Settings) {
        self.inner
            .sleeper
            .set_settings(sleep_settings(settings))
            .await;
    }

    fn set(&self, f: impl FnOnce(&mut EngineSnapshot)) {
        self.inner.snapshot.send_modify(f);
        let snap = self.snapshot();
        tracing::info!(state = ?snap.state, step = ?snap.step, "état");
        let _ = self.inner.events.send(ServiceEvent::State(snap));
    }

    fn emit(&self, event: ServiceEvent) {
        let _ = self.inner.events.send(event);
    }

    /// Lettres des lecteurs partagés avec la machine en marche (vide si arrêtée).
    pub async fn shared_drives(&self) -> Vec<String> {
        if let Some(r) = self.inner.running.lock().await.as_ref() {
            return r.shares.keys().cloned().collect();
        }
        self.inner
            .attaching_shares
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_default()
    }

    /// Ni machine en marche, ni machine en cours de démarrage.
    pub async fn is_stopped(&self) -> bool {
        self.inner.running.lock().await.is_none()
            && self.inner.attaching_shares.lock().unwrap().is_none()
    }

    /// Recalcule la table `*.solon.local` et le bloc du fichier `hosts` d'après les conteneurs en marche.
    async fn update_domains(&self, endpoints: &[solon_core::protocol::ContainerEndpoint]) {
        *self.inner.endpoints.lock().await = endpoints.to_vec();
        let map = crate::domains::domains_for(endpoints);
        *self.inner.domains.write().await = map.clone();
        if let Err(e) = tokio::task::spawn_blocking(move || crate::domains::write_hosts_block(&map))
            .await
            .unwrap_or_else(|e| Err(std::io::Error::other(e)))
        {
            tracing::warn!("fichier hosts non mis à jour : {e}");
        }
    }

    /// Lance le mandataire HTTP des domaines locaux s'il ne tourne pas et que le port 80 est libre.
    async fn start_http_proxy(&self) {
        let mut p = self.inner.proxies.lock().await;
        if p.http.is_some() {
            return;
        }
        match crate::domains::bind_proxy().await {
            Ok(listener) => {
                let domains = self.inner.domains.clone();
                let sleeper = self.inner.sleeper.clone();
                let trace = self.inner.trace.clone();
                p.http = Some(tokio::spawn(async move {
                    if let Err(e) =
                        crate::domains::serve_proxy(listener, domains, sleeper, trace).await
                    {
                        tracing::warn!("mandataire des domaines locaux arrêté : {e}");
                    }
                }));
                self.set(|s| s.local_domains = true);
            }
            Err(e) => {
                tracing::warn!("domaines locaux indisponibles (port 80 occupé ?) : {e}");
                self.set(|s| s.local_domains = false);
            }
        }
    }

    /// Lance le mandataire HTTPS : autorité locale (créée et installée une fois) + port 443.
    async fn start_https_proxy(&self) {
        let mut p = self.inner.proxies.lock().await;
        if p.https.is_some() {
            return;
        }
        let ca = match p.ca.clone() {
            Some(ca) => ca,
            None => {
                let ca_dir = self.inner.cfg.paths.root.join("ca");
                match tokio::task::spawn_blocking(move || {
                    crate::domains::LocalCa::load_or_create(&ca_dir)
                })
                .await
                .unwrap_or_else(|e| Err(std::io::Error::other(e)))
                {
                    Ok(ca) => {
                        p.ca = Some(ca.clone());
                        ca
                    }
                    Err(e) => {
                        tracing::warn!("autorité de certification locale indisponible : {e}");
                        return;
                    }
                }
            }
        };
        match crate::domains::bind_tls_proxy().await {
            Ok(listener) => {
                let domains = self.inner.domains.clone();
                let sleeper = self.inner.sleeper.clone();
                let trace = self.inner.trace.clone();
                p.https = Some(tokio::spawn(async move {
                    if let Err(e) =
                        crate::domains::serve_tls_proxy(listener, domains, ca, sleeper, trace).await
                    {
                        tracing::warn!("mandataire HTTPS arrêté : {e}");
                    }
                }));
                self.set(|s| s.local_domains_tls = true);
            }
            Err(e) => {
                tracing::warn!("HTTPS local indisponible (port 443 occupé ?) : {e}");
                self.set(|s| s.local_domains_tls = false);
            }
        }
    }

    /// Arrête les mandataires dont `http` / `https` est vrai, et attend que leur port soit rendu.
    async fn stop_domain_proxies(&self, http: bool, https: bool) {
        let (h, t) = {
            let mut p = self.inner.proxies.lock().await;
            (
                if http { p.http.take() } else { None },
                if https { p.https.take() } else { None },
            )
        };
        for task in [h, t].into_iter().flatten() {
            task.abort();
            let _ = task.await;
        }
        self.set(|s| {
            if http {
                s.local_domains = false;
            }
            if https {
                s.local_domains_tls = false;
            }
        });
    }

    /// Le conteneur gagne toujours : cède le port 80 ou 443 à un conteneur qui le publie, et le
    /// reprend quand plus aucun ne le publie. À appeler avant d'ouvrir les relais de ports.
    async fn sync_domain_proxies(&self, bindings: &[solon_core::protocol::PortBinding]) {
        let (http_on, https_on) = {
            let p = self.inner.proxies.lock().await;
            (p.http.is_some(), p.https.is_some())
        };
        let want_80 = container_publishes(bindings, 80);
        let want_443 = container_publishes(bindings, 443);
        if (want_80 && http_on) || (want_443 && https_on) {
            if want_80 && http_on {
                tracing::info!(
                    "un conteneur publie le port 80 : les domaines locaux le lui cèdent"
                );
            }
            if want_443 && https_on {
                tracing::info!(
                    "un conteneur publie le port 443 : les domaines locaux le lui cèdent"
                );
            }
            self.stop_domain_proxies(want_80 && http_on, want_443 && https_on)
                .await;
        }
        if !want_80 && !http_on {
            self.start_http_proxy().await;
        }
        if !want_443 && !https_on {
            self.start_https_proxy().await;
        }
    }

    fn step(&self, step: ProvisionStep) {
        self.set(|s| {
            s.state = Some(EngineState::Starting);
            s.step = Some(step);
            s.error = None;
        });
    }

    /// Démarre le moteur (idempotent). Rend la main quand le moteur est prêt ou en échec.
    pub async fn start(&self) -> Result<()> {
        let _op = self.inner.op.lock().await;
        if self.inner.running.lock().await.is_some() {
            return Ok(());
        }
        self.inner
            .stopping
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let t0 = Instant::now();
        let provisioned = self.provision().await;
        // `running` prend le relais des lecteurs partagés ; en cas d'échec, plus rien n'est servi.
        let provisioned = match provisioned {
            Ok(running) => {
                *self.inner.running.lock().await = Some(running);
                Ok(())
            }
            Err(e) => Err(e),
        };
        *self.inner.attaching_shares.lock().unwrap() = None;
        let ready = match provisioned {
            Ok(()) => self
                .inner
                .running
                .lock()
                .await
                .as_ref()
                .map(|r| (r.network.address.to_string(), r.vm.id().to_owned()))
                .ok_or_else(|| SolonError::internal("machine arrêtée pendant son démarrage")),
            Err(e) => Err(e),
        };
        match ready {
            Ok((guest_address, vm_id)) => {
                let boot_ms = t0.elapsed().as_millis() as u64;
                self.set(|s| {
                    s.state = Some(EngineState::Ready);
                    s.step = Some(ProvisionStep::Ready);
                    s.error = None;
                    s.vm_id = Some(vm_id);
                    s.last_boot_ms = Some(boot_ms);
                    s.ready_since_unix_ms = Some(settings::now_unix_ms());
                    s.guest_address = Some(guest_address);
                    s.docker_pipe = Some(solon_core::ipc::DOCKER_PIPE.into());
                });
                // Relance de ce qui tournait à l'arrêt précédent, en tâche de fond : le moteur est
                // déjà prêt pour l'utilisateur.
                let engine = self.clone();
                tokio::spawn(async move { engine.resume_after_start().await });
                Ok(())
            }
            Err(e) => {
                tracing::error!("provisionnement : {e}");
                self.stop_domain_proxies(true, true).await;
                // Nettoyage de ce qui a pu être créé.
                let _ = HcsVm::terminate_orphans(None);
                let _ = network::delete_network();
                self.set(|s| {
                    s.state = Some(EngineState::Failed);
                    s.error = Some(e.clone());
                });
                Err(e)
            }
        }
    }

    async fn provision(&self) -> Result<Running> {
        let cfg = &self.inner.cfg;
        cfg.paths.ensure_dirs()?;
        // Les réglages (mémoire, processeurs, disque) sont relus à chaque démarrage : « appliqués au
        // prochain démarrage du moteur » comme l'annonce l'interface.
        let settings = settings::load_settings(&cfg.paths.settings_file());

        self.step(ProvisionStep::CheckingPrerequisites);
        let prereq = tokio::task::spawn_blocking(solon_prereq::check)
            .await
            .map_err(|e| SolonError::internal(e.to_string()))?;
        if !prereq.ok {
            let first = prereq.items.iter().find(|i| !i.ok && i.blocking);
            let (code, detail) = first
                .map(|i| (i.code.unwrap_or(ErrorCode::Internal), i.detail.clone()))
                .unwrap_or((ErrorCode::Internal, String::new()));
            return Err(SolonError::new(
                code,
                format!("prérequis manquant : {detail}"),
            ));
        }

        self.step(ProvisionStep::CleaningOrphans);
        let state_path = cfg.paths.state_file();
        let previous = settings::load_state(&state_path);
        if let Some(prev_id) = previous.vm_id.as_deref() {
            // Rattachement : le service a redémarré alors que la machine tourne encore ?
            if let Ok(vm) = HcsVm::open(prev_id) {
                if let Ok(rid) = vm.runtime_id() {
                    if let Ok(guid) = GUID::try_from(rid.as_str()) {
                        if let Ok(agent) = AgentClient::connect(&guid, Duration::from_secs(2)).await
                        {
                            if agent.ping().await.is_ok() {
                                tracing::warn!(
                                    id = prev_id,
                                    "rattachement à une machine encore en marche"
                                );
                                let mut running = self
                                    .attach(
                                        Arc::new(vm),
                                        guid,
                                        agent,
                                        previous.endpoint_id.clone(),
                                        boot_shares(&previous.shares),
                                    )
                                    .await?;
                                if let Some(addr) = previous
                                    .guest_address
                                    .as_deref()
                                    .and_then(|a| a.parse().ok())
                                {
                                    running.network.address = addr;
                                    let _ = tokio::task::spawn_blocking(move || {
                                        crate::domains::ensure_route(addr)
                                    })
                                    .await;
                                }
                                self.set(|s| {
                                    s.image_version = previous.image_version.clone();
                                    s.reattached = true;
                                });
                                return Ok(running);
                            }
                        }
                    }
                }
            }
            if !previous.clean_shutdown {
                tracing::warn!(
                    "le dernier arrêt n'était pas propre (coupure ou crash) ; le disque de données sera vérifié"
                );
                self.set(|s| s.recovered_from_crash = true);
            }
        }
        self.step(ProvisionStep::VerifyingImage);
        let image_dir = cfg.image_dir.clone();
        let image = tokio::task::spawn_blocking(move || ResolvedImage::load_verified(&image_dir))
            .await
            .map_err(|e| SolonError::internal(e.to_string()))?
            .map_err(|e| SolonError::new(ErrorCode::ImageCorrupted, e))?;
        self.set(|s| s.image_version = Some(image.manifest.version.clone()));

        self.step(ProvisionStep::PreparingDataDisk);
        let disk_path = cfg.paths.data_disk();
        let gib = settings.data_disk_gib;
        tokio::task::spawn_blocking(move || crate::disk::ensure_data_disk(&disk_path, gib))
            .await
            .map_err(|e| SolonError::internal(e.to_string()))??;

        let terminated = tokio::task::spawn_blocking(|| HcsVm::terminate_orphans(None))
            .await
            .map_err(|e| SolonError::internal(e.to_string()))??;
        if !terminated.is_empty() {
            tracing::warn!(?terminated, "machines orphelines terminées");
        }

        let vm_id = solon_vm_hcs::new_vm_id();
        self.step(ProvisionStep::CreatingNetwork);
        let id_for_net = vm_id.clone();
        let guest_net =
            tokio::task::spawn_blocking(move || network::ensure_network_and_endpoint(&id_for_net))
                .await
                .map_err(|e| SolonError::internal(e.to_string()))??;

        self.step(ProvisionStep::CreatingMachine);
        // Lecteurs partagés lors des sessions précédentes : déclarés dès la création (le périphérique Plan9
        // n'accepte des ajouts à chaud que s'il existe) et remontés par l'agent avant dockerd.
        let shares = boot_shares(&previous.shares);
        let mut cmdline = image.manifest.kernel_cmdline.clone();
        if !shares.is_empty() {
            let list: Vec<String> = shares
                .iter()
                .map(|sh| format!("{}:{}", sh.name, sh.port))
                .collect();
            cmdline.push_str(&format!(" solon.shares={}", list.join(",")));
        }
        // Repli 9P : indisponible sur Windows Famille (le partage Plan9 exige le service `vmms`).
        if settings.legacy_file_sharing && !solon_prereq::is_home_edition() {
            cmdline.push_str(" solon.fs=9p");
        }
        let vm_config = VmConfig {
            id: vm_id.clone(),
            name: "solon".into(),
            kernel: image.kernel(),
            initrd: image.initrd(),
            cmdline,
            memory_mb: settings.memory_mb,
            processors: settings.processors,
            disks: vec![
                DiskAttachment {
                    path: image.rootfs(),
                    read_only: true,
                },
                DiskAttachment {
                    path: cfg.paths.data_disk(),
                    read_only: false,
                },
            ],
            shares: shares.clone(),
            serial_pipe: Some(CONSOLE_PIPE.into()),
            network_adapter: Some(NetworkAdapterConfig {
                endpoint_id: guest_net.endpoint_id.clone(),
                mac_address: if guest_net.mac_address.is_empty() {
                    None
                } else {
                    Some(guest_net.mac_address.clone())
                },
            }),
        };
        let vm = Arc::new(
            tokio::task::spawn_blocking(move || HcsVm::create(&vm_config))
                .await
                .map_err(|e| SolonError::internal(e.to_string()))??,
        );
        settings::save_state(
            &state_path,
            &PersistedState {
                vm_id: Some(vm_id.clone()),
                endpoint_id: Some(guest_net.endpoint_id.clone()),
                guest_address: Some(guest_net.address.to_string()),
                image_version: Some(image.manifest.version.clone()),
                shares: shares.iter().map(|sh| sh.name.clone()).collect(),
                // Conservé pour `resume_after_start`, qui lit l'état une fois le moteur prêt.
                resume_projects: previous.resume_projects.clone(),
                resume_containers: previous.resume_containers.clone(),
                clean_shutdown: false,
                updated_unix_ms: settings::now_unix_ms(),
            },
        )?;

        self.step(ProvisionStep::Booting);
        let console_task = spawn_console_logger();
        {
            let vm = vm.clone();
            tokio::task::spawn_blocking(move || vm.start())
                .await
                .map_err(|e| SolonError::internal(e.to_string()))??;
        }
        let runtime_id = vm.runtime_id()?;
        tracing::info!(vm_id, runtime_id, "machine démarrée");
        let guid = GUID::try_from(runtime_id.as_str())
            .map_err(|e| SolonError::internal(format!("RuntimeId : {e}")))?;

        self.step(ProvisionStep::WaitingAgent);
        let agent = AgentClient::connect(&guid, Duration::from_secs(30)).await?;
        let health: HealthReport = agent
            .call_typed(Command::Health, Duration::from_secs(10))
            .await?;
        if health.protocol_version != PROTOCOL_VERSION {
            return Err(SolonError::new(
                ErrorCode::ImageCorrupted,
                format!(
                    "agent en protocole {} (service : {PROTOCOL_VERSION})",
                    health.protocol_version
                ),
            ));
        }

        self.step(ProvisionStep::ConfiguringNetwork);
        agent
            .call(
                Command::ConfigureNetwork(guest_net.to_config()),
                Duration::from_secs(20),
            )
            .await?;

        let mut running = self
            .attach(vm, guid, agent, Some(guest_net.endpoint_id.clone()), shares)
            .await?;
        // Route Windows vers le réseau des conteneurs : domaines locaux sans port publié.
        let guest_ip = guest_net.address;
        if let Err(e) = tokio::task::spawn_blocking(move || crate::domains::ensure_route(guest_ip))
            .await
            .unwrap_or_else(|e| Err(std::io::Error::other(e)))
        {
            tracing::warn!("route vers les conteneurs non posée : {e}");
        }
        running.network = guest_net;
        running.tasks.push(console_task);
        Ok(running)
    }

    /// Branche les tâches de supervision (événements, relais, sortie) sur une machine démarrée et
    /// attend que dockerd réponde.
    async fn attach(
        &self,
        vm: Arc<HcsVm>,
        guid: GUID,
        agent: Arc<AgentClient>,
        endpoint_id: Option<String>,
        shares: Vec<solon_core::vm::HostShare>,
    ) -> Result<Running> {
        self.step(ProvisionStep::WaitingEngine);
        // Serveur de fichiers solonfs (FUSE côté invité), lancé avant d'attendre dockerd : voir
        // `Inner::attaching_shares`.
        *self.inner.attaching_shares.lock().unwrap() =
            Some(shares.iter().map(|sh| sh.name.clone()).collect());
        let fileserver = {
            let engine = self.clone();
            tokio::spawn(async move {
                crate::fileserver::serve(engine, guid).await;
            })
        };
        let mut events = AgentEvents::connect(&guid, Duration::from_secs(10)).await?;
        let deadline = Instant::now() + Duration::from_secs(90);
        let mut ports = PortRelays::new(self.inner.sleeper.clone());
        self.inner.sleeper.set_agent(Some(agent.clone())).await;
        let mut initial_ports = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let ev = tokio::time::timeout(remaining, events.next())
                .await
                .map_err(|_| {
                    SolonError::new(
                        ErrorCode::EngineUnreachable,
                        "dockerd n'a pas démarré dans le délai",
                    )
                })??;
            match ev {
                Some(AgentEvent::EngineReady { .. }) => break,
                Some(AgentEvent::PortsChanged { bindings }) => initial_ports = bindings,
                Some(AgentEvent::Log { level, message }) => {
                    tracing::debug!(?level, "agent : {message}")
                }
                Some(_) => {}
                None => {
                    return Err(SolonError::new(
                        ErrorCode::AgentUnreachable,
                        "flux d'événements fermé par l'agent",
                    ));
                }
            }
        }
        ports.apply(&initial_ports, guid);
        self.set(|s| s.published_ports = initial_ports.clone());
        self.update_domains(&[]).await;

        let mut tasks = Vec::new();

        tasks.push(tokio::spawn(self.inner.sleeper.clone().run()));

        {
            let engine = self.clone();

            tasks.push(tokio::spawn(async move {
                loop {
                    engine.inner.sleeper.changed().await;

                    let sleeping = engine.inner.sleeper.sleeping().await;

                    engine.inner.snapshot.send_modify(|s| s.sleeping = sleeping);

                    let snap = engine.snapshot();

                    let _ = engine.inner.events.send(ServiceEvent::State(snap));
                }
            }));
        }
        // Domaines locaux : mandataires sur 127.0.0.1:80 et 443, si les ports sont libres. Ils les
        // céderont à un conteneur qui les publie (voir `sync_domain_proxies`).
        self.start_http_proxy().await;
        self.start_https_proxy().await;
        tasks.push(self.spawn_event_loop(events, guid));
        tasks.push(crate::trace::spawn_collector(
            self.inner.trace.clone(),
            guid,
            self.inner.sleeper.clone(),
        ));
        tasks.push(self.spawn_exit_watcher(vm.clone()));
        // Le mandataire de l'API Docker (`\\.\pipe\solon`) n'est pas ici : il vit avec le service
        // (voir `main::run_core`) pour que le pipe existe avant la machine et lui survive.
        tasks.push(fileserver);
        tasks.push(tokio::spawn(async move {
            if let Err(e) = solon_hvsock::relay::serve_named_pipe_with_sddl(
                solon_core::ipc::EXEC_PIPE.into(),
                guid,
                solon_core::protocol::PORT_EXEC,
                Some(solon_hvsock::relay::DOCKER_PIPE_SDDL),
            )
            .await
            {
                tracing::error!("relais d'exécution en flux arrêté : {e}");
            }
        }));
        tasks.push(tokio::spawn(async move {
            if let Err(e) = solon_hvsock::relay::serve_named_pipe_with_sddl(
                solon_core::ipc::SHELL_PIPE.into(),
                guid,
                solon_core::protocol::PORT_SHELL,
                Some(solon_hvsock::relay::DOCKER_PIPE_SDDL),
            )
            .await
            {
                tracing::error!("relais du terminal machine arrêté : {e}");
            }
        }));

        Ok(Running {
            vm,
            guid,
            agent,
            network: GuestNetwork {
                network_id: String::new(),
                endpoint_id: endpoint_id.unwrap_or_default(),
                mac_address: String::new(),
                address: std::net::Ipv4Addr::UNSPECIFIED,
                prefix_len: 24,
                gateway: std::net::Ipv4Addr::UNSPECIFIED,
                dns: vec![],
            },
            tasks,
            ports,
            shares: shares.into_iter().map(|sh| (sh.name.clone(), sh)).collect(),
        })
    }

    fn spawn_event_loop(&self, mut events: AgentEvents, guid: GUID) -> JoinHandle<()> {
        let engine = self.clone();
        tokio::spawn(async move {
            loop {
                match events.next().await {
                    Ok(Some(AgentEvent::PortsChanged { bindings })) => {
                        engine.sync_domain_proxies(&bindings).await;
                        if let Some(r) = engine.inner.running.lock().await.as_mut() {
                            r.ports.apply(&bindings, guid);
                        }

                        engine
                            .inner
                            .snapshot
                            .send_modify(|s| s.published_ports = bindings.clone());
                        engine.emit(ServiceEvent::Ports { bindings });
                    }
                    Ok(Some(AgentEvent::Container { action, id, name })) => {
                        engine.inner.sleeper.on_container_event(&action, &id).await;
                        engine.emit(ServiceEvent::Container { action, id, name })
                    }
                    Ok(Some(AgentEvent::EndpointsChanged { endpoints })) => {
                        engine.inner.sleeper.update_endpoints(&endpoints).await;
                        engine.update_domains(&endpoints).await;
                    }
                    Ok(Some(AgentEvent::DiskPressure { used_pct, free_mb })) => {
                        tracing::warn!(used_pct, free_mb, "disque de données presque plein");
                        engine.emit(ServiceEvent::DiskPressure { used_pct, free_mb })
                    }
                    Ok(Some(AgentEvent::EngineDown { exit, restarts })) => {
                        tracing::warn!(exit, restarts, "dockerd arrêté dans l'invité");
                        engine.set(|s| s.state = Some(EngineState::Degraded));
                    }
                    Ok(Some(AgentEvent::EngineReady { .. })) => {
                        if engine.snapshot().state == Some(EngineState::Degraded) {
                            engine.set(|s| s.state = Some(EngineState::Ready));
                        }
                    }
                    Ok(Some(AgentEvent::Log { level, message })) => {
                        engine.emit(ServiceEvent::Log {
                            level: format!("{level:?}").to_lowercase(),
                            message,
                        });
                    }
                    Ok(Some(AgentEvent::Hello { .. })) => {}
                    Ok(None) | Err(_) => {
                        if !engine
                            .inner
                            .stopping
                            .load(std::sync::atomic::Ordering::SeqCst)
                        {
                            tracing::error!("flux d'événements de l'agent perdu");
                            engine.set(|s| {
                                s.state = Some(EngineState::Failed);
                                s.error = Some(SolonError::new(
                                    ErrorCode::AgentUnreachable,
                                    "connexion à l'agent perdue",
                                ));
                            });
                        }
                        return;
                    }
                }
            }
        })
    }

    fn spawn_exit_watcher(&self, vm: Arc<HcsVm>) -> JoinHandle<()> {
        let engine = self.clone();
        tokio::task::spawn_blocking(move || {
            let exit = loop {
                if let Some(e) = vm.wait_exit(Duration::from_secs(1)) {
                    break e;
                }
                if engine
                    .inner
                    .stopping
                    .load(std::sync::atomic::Ordering::SeqCst)
                {
                    return;
                }
            };
            if !engine
                .inner
                .stopping
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                tracing::error!(?exit.data, "la machine s'est arrêtée de façon inattendue");
                engine.set(|s| {
                    s.state = Some(EngineState::Failed);
                    s.error = Some(SolonError::new(
                        ErrorCode::VmBootTimeout,
                        format!("arrêt inattendu de la machine : {:?}", exit.data),
                    ));
                });
            }
        })
    }

    /// Arrêt propre (ou forcé) ; idempotent.
    pub async fn stop(&self, force: bool) -> Result<()> {
        let _op = self.inner.op.lock().await;
        self.inner
            .stopping
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let Some(mut running) = self.inner.running.lock().await.take() else {
            let _ = HcsVm::terminate_orphans(None);
            let _ = network::delete_network();
            self.set(|s| {
                s.state = Some(EngineState::Stopped);
                s.step = None;
            });
            return Ok(());
        };
        self.set(|s| s.state = Some(EngineState::Stopping));
        self.stop_domain_proxies(true, true).await;
        running.ports.clear();
        for t in running.tasks.drain(..) {
            t.abort();
        }
        let mut graceful = false;
        // Ce qui tourne à l'instant de l'arrêt, pour le relancer au prochain démarrage (Docker ne
        // redémarre de lui-même que les conteneurs `always` / `unless-stopped`).
        let (resume_projects, resume_containers) = if force {
            (Vec::new(), Vec::new())
        } else {
            let (mut projects, mut containers) = running_now(&running.agent).await;
            if projects.is_empty() && containers.is_empty() {
                // `docker ps` n'a rien répondu (agent déjà occupé, délai) : on se rabat sur la dernière
                // liste de conteneurs en marche annoncée par l'agent. Constaté à l'installation de la
                // 0.1.7 : treize conteneurs arrêtés, aucun relancé.
                let last = self.inner.endpoints.lock().await.clone();
                for e in &last {
                    match &e.compose_project {
                        Some(p) if !projects.contains(p) => projects.push(p.clone()),
                        Some(_) => {}
                        None => containers.push(e.id.clone()),
                    }
                }
                if !projects.is_empty() || !containers.is_empty() {
                    tracing::info!(
                        "en marche à l'arrêt (d'après l'agent) : {} projet(s), {} conteneur(s) isolé(s)",
                        projects.len(),
                        containers.len()
                    );
                }
            }
            (projects, containers)
        };
        if !force {
            match running
                .agent
                .call(Command::Shutdown { timeout_s: 10 }, Duration::from_secs(20))
                .await
            {
                Ok(_) => {
                    let vm = running.vm.clone();
                    let exit =
                        tokio::task::spawn_blocking(move || vm.wait_exit(Duration::from_secs(40)))
                            .await
                            .ok()
                            .flatten();
                    graceful = exit
                        .as_ref()
                        .is_some_and(|e| e.kind == HcsEventKind::SystemExited);
                    if !graceful {
                        tracing::warn!("l'invité n'a pas éteint la machine dans le délai");
                    }
                }
                Err(e) => tracing::warn!("arrêt propre impossible ({e}), terminaison forcée"),
            }
        }
        if !graceful {
            let vm = running.vm.clone();
            let _ = tokio::task::spawn_blocking(move || vm.terminate()).await;
        }
        let _ = tokio::task::spawn_blocking(network::delete_network).await;
        let state_path = self.inner.cfg.paths.state_file();
        let mut st = settings::load_state(&state_path);
        st.clean_shutdown = true;
        st.resume_projects = resume_projects;
        st.resume_containers = resume_containers;
        st.updated_unix_ms = settings::now_unix_ms();
        let _ = settings::save_state(&state_path, &st);
        self.update_domains(&[]).await;
        self.inner.sleeper.set_agent(None).await;
        let _ = tokio::task::spawn_blocking(crate::domains::remove_route).await;
        self.set(|s| {
            s.state = Some(EngineState::Stopped);
            s.step = None;
            s.local_domains = false;
            s.local_domains_tls = false;
            s.sleeping.clear();
            s.published_ports.clear();
            s.guest_address = None;
            s.ready_since_unix_ms = None;
        });
        Ok(())
    }

    pub async fn restart(&self) -> Result<()> {
        self.stop(false).await?;
        self.start().await
    }

    /// Exécute une commande shell dans la machine via l'agent.
    pub async fn exec(
        &self,
        command: String,
        timeout_s: u64,
    ) -> Result<solon_core::protocol::ExecResult> {
        let agent = self
            .inner
            .running
            .lock()
            .await
            .as_ref()
            .map(|r| r.agent.clone())
            .ok_or_else(|| {
                SolonError::new(ErrorCode::EngineUnreachable, "le moteur n'est pas démarré")
            })?;
        agent
            .call_typed(
                Command::Exec {
                    command,
                    timeout_s: Some(timeout_s.clamp(1, 3600)),
                },
                Duration::from_secs(timeout_s.clamp(1, 3600) + 5),
            )
            .await
    }

    /// Partage le lecteur d'un chemin Windows vers la machine (une fois par lecteur) et renvoie
    /// le chemin traduit côté invité.
    pub async fn ensure_share(&self, host_path: &str) -> Result<solon_core::ipc::ShareInfo> {
        let (drive, guest_path) = solon_core::ipc::guest_path_for(host_path).ok_or_else(|| {
            SolonError::new(
                ErrorCode::Io,
                format!("chemin non partageable : {host_path}"),
            )
        })?;
        let host_root = format!("{}:\\", drive.to_ascii_uppercase());
        if !std::path::Path::new(&host_root).exists() {
            return Err(SolonError::new(
                ErrorCode::Io,
                format!("lecteur introuvable : {host_root}"),
            ));
        }
        let guest_root = format!("/mnt/host/{drive}");
        // Le 9P de Windows est monté en secours sous /mnt/host9p ; /mnt/host est servi par solonfs
        // (sauf réglage de repli, où le 9P garde /mnt/host).
        let legacy = settings::load_settings(&self.inner.cfg.paths.settings_file())
            .legacy_file_sharing
            && !solon_prereq::is_home_edition();
        let nine_p_target = if legacy {
            guest_root.clone()
        } else {
            format!("/mnt/host9p/{drive}")
        };
        let mut guard = self.inner.running.lock().await;
        let running = guard.as_mut().ok_or_else(|| {
            SolonError::new(ErrorCode::EngineUnreachable, "le moteur n'est pas démarré")
        })?;
        let mounted_now = if running.shares.contains_key(&drive) {
            false
        } else {
            // Premier port libre : après un lecteur absent au démarrage, `9100 + nombre de partages`
            // retomberait sur un port déjà servi, et le nouveau lecteur lirait l'ancien.
            let used: std::collections::HashSet<u32> =
                running.shares.values().map(|s| s.port).collect();
            let port = (9100u32..).find(|p| !used.contains(p)).unwrap_or(9100);
            let share = solon_core::vm::HostShare {
                name: drive.clone(),
                host_path: host_root.clone().into(),
                port,
                read_only: false,
            };
            let vm = running.vm.clone();
            let s = share.clone();
            tokio::task::spawn_blocking(move || vm.add_share(&s))
                .await
                .map_err(|e| SolonError::internal(e.to_string()))??;
            let mounted = running
                .agent
                .call(
                    Command::MountShare(solon_core::protocol::MountShareRequest {
                        name: drive.clone(),
                        port,
                        target: nine_p_target,
                        read_only: false,
                        extra_options: String::new(),
                    }),
                    Duration::from_secs(30),
                )
                .await;
            if let Err(e) = mounted {
                // Le partage HCS existe déjà : le laisser rendrait le lecteur impartageable jusqu'au
                // redémarrage (HCS refuse un doublon). On le retire pour pouvoir réessayer.
                let vm = running.vm.clone();
                let s = share.clone();
                if let Err(e2) = tokio::task::spawn_blocking(move || vm.remove_share(&s)).await {
                    tracing::warn!("retrait du partage après échec de montage : {e2}");
                }
                return Err(e);
            }
            running.shares.insert(drive.clone(), share);
            tracing::info!(drive, port, "lecteur partagé vers la machine");
            let state_path = self.inner.cfg.paths.state_file();
            let mut st = settings::load_state(&state_path);
            if !st.shares.contains(&drive) {
                st.shares.push(drive.clone());
                st.updated_unix_ms = settings::now_unix_ms();
                if let Err(e) = settings::save_state(&state_path, &st) {
                    tracing::warn!("état des partages non enregistré : {e}");
                }
            }
            true
        };
        Ok(solon_core::ipc::ShareInfo {
            drive,
            host_root,
            guest_root,
            guest_path,
            mounted_now,
        })
    }

    pub async fn list_shares(&self) -> Vec<solon_core::vm::HostShare> {
        self.inner
            .running
            .lock()
            .await
            .as_ref()
            .map(|r| r.shares.values().cloned().collect())
            .unwrap_or_default()
    }

    /// Santé rapportée par l'agent (None si le moteur ne tourne pas).
    /// Compteurs bruts de la machine (écran Activité).
    pub async fn metrics(&self) -> Result<solon_core::protocol::MachineMetrics> {
        let agent = self
            .inner
            .running
            .lock()
            .await
            .as_ref()
            .map(|r| r.agent.clone())
            .ok_or_else(|| {
                SolonError::new(ErrorCode::EngineUnreachable, "le moteur n'est pas démarré")
            })?;
        agent
            .call_typed(Command::Metrics, Duration::from_secs(5))
            .await
    }

    pub async fn health(&self) -> Option<HealthReport> {
        let agent = self
            .inner
            .running
            .lock()
            .await
            .as_ref()
            .map(|r| r.agent.clone())?;
        agent
            .call_typed(Command::Health, Duration::from_secs(5))
            .await
            .ok()
    }

    pub async fn guest_guid(&self) -> Option<GUID> {
        self.inner.running.lock().await.as_ref().map(|r| r.guid)
    }
}

/// Lit la console série de l'invité (pipe servi par vmwp) et la journalise (cible `guest`).
impl Engine {
    /// Après « moteur prêt » : relance les projets Compose et les conteneurs isolés qui tournaient au
    /// dernier arrêt propre (réglage `resume_running`). Compose respecte l'ordre des dépendances
    /// (`depends_on`) ; si un projet n'est plus reconstituable depuis les étiquettes, ses conteneurs
    /// sont démarrés un à un.
    async fn resume_after_start(&self) {
        let paths = &self.inner.cfg.paths;
        let settings = settings::load_settings(&paths.settings_file());
        let state_path = paths.state_file();
        let mut st = settings::load_state(&state_path);
        let mut projects: Vec<String> = Vec::new();
        let mut containers: Vec<String> = Vec::new();
        if settings.resume_running {
            projects.extend(st.resume_projects.iter().cloned());
            containers.extend(st.resume_containers.iter().cloned());
        }
        // Consommé : un arrêt forcé ou un plantage ne relancera pas deux fois la même liste.
        if !st.resume_projects.is_empty() || !st.resume_containers.is_empty() {
            st.resume_projects.clear();
            st.resume_containers.clear();
            let _ = settings::save_state(&state_path, &st);
        }
        if projects.is_empty() && containers.is_empty() {
            return;
        }
        // Laisse dockerd finir de charger son état.
        tokio::time::sleep(Duration::from_secs(2)).await;
        let mut script = String::new();
        for p in &projects {
            let q = shell_quote(p);
            script.push_str(&format!(
                "docker compose -p {q} start >/dev/null 2>&1 || docker start $(docker ps -aq --filter label=com.docker.compose.project={q}) >/dev/null 2>&1 && echo \"project {q} started\" || echo \"project {q} failed\"\n"
            ));
        }
        if !containers.is_empty() {
            let ids: Vec<String> = containers.iter().map(|c| shell_quote(c)).collect();
            script.push_str(&format!(
                "docker start {} >/dev/null 2>&1 && echo \"containers started\" || echo \"containers failed\"\n",
                ids.join(" ")
            ));
        }
        match self.exec(script, 120).await {
            Ok(r) => {
                for line in r.stdout.lines() {
                    tracing::info!("relance au démarrage : {line}");
                }
                let started: Vec<String> = projects
                    .iter()
                    .filter(|p| r.stdout.contains(&format!("project '{p}' started")))
                    .cloned()
                    .collect();
                if !started.is_empty()
                    || (!containers.is_empty() && r.stdout.contains("containers started"))
                {
                    self.emit(ServiceEvent::Resumed {
                        projects: started,
                        containers: if r.stdout.contains("containers started") {
                            containers.len()
                        } else {
                            0
                        },
                    });
                }
                if !r.stderr.trim().is_empty() {
                    tracing::warn!("relance au démarrage : {}", r.stderr.trim());
                }
            }
            Err(e) => tracing::warn!("relance au démarrage impossible : {e}"),
        }
    }
}

/// Projets Compose et conteneurs isolés en marche à cet instant, d'après `docker ps` dans la machine.
async fn running_now(agent: &AgentClient) -> (Vec<String>, Vec<String>) {
    let result: Result<solon_core::protocol::ExecResult> = agent
        .call_typed(
            Command::Exec {
                command: "docker ps --no-trunc --format '{{.ID}}\t{{.Label \"com.docker.compose.project\"}}'"
                    .to_owned(),
                timeout_s: Some(10),
            },
            Duration::from_secs(15),
        )
        .await;
    let mut projects = Vec::new();
    let mut containers = Vec::new();
    if let Ok(r) = result {
        for line in r.stdout.lines() {
            let mut parts = line.split('\t');
            let id = parts.next().unwrap_or("").trim();
            let project = parts.next().unwrap_or("").trim();
            if id.is_empty() {
                continue;
            }
            if project.is_empty() {
                containers.push(id.to_owned());
            } else if !projects.iter().any(|p| p == project) {
                projects.push(project.to_owned());
            }
        }
    }
    if !projects.is_empty() || !containers.is_empty() {
        tracing::info!(
            "en marche à l'arrêt : {} projet(s), {} conteneur(s) isolé(s)",
            projects.len(),
            containers.len()
        );
    }
    (projects, containers)
}

/// Entoure une valeur de guillemets simples pour le shell de la machine.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn spawn_console_logger() -> JoinHandle<()> {
    tokio::task::spawn_blocking(|| {
        use std::io::Read;
        let deadline = Instant::now() + Duration::from_secs(15);
        let file = loop {
            match std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(CONSOLE_PIPE)
            {
                Ok(f) => break Some(f),
                Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                Err(e) => {
                    tracing::warn!("console invité inaccessible : {e}");
                    break None;
                }
            }
        };
        let Some(mut file) = file else { return };
        let mut buf = [0u8; 4096];
        let mut pending = Vec::new();
        loop {
            match file.read(&mut buf) {
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    pending.extend_from_slice(&buf[..n]);
                    while let Some(pos) = pending.iter().position(|&b| b == b'\n') {
                        let line: Vec<u8> = pending.drain(..=pos).collect();
                        let text = String::from_utf8_lossy(&line)
                            .trim_end_matches(['\r', '\n'])
                            .to_owned();
                        if text.contains("[solon-agent")
                            || text.contains("SOLON-")
                            || text.contains("level=error")
                            || text.contains("level=fatal")
                        {
                            tracing::info!(target: "guest", "{text}");
                        } else {
                            tracing::debug!(target: "guest", "{text}");
                        }
                    }
                }
            }
        }
    })
}

/// Partages à rétablir au démarrage : les lecteurs mémorisés qui existent encore, dans l'ordre
/// d'ajout. Les ports vsock sont attribués à la suite à partir de 9100 **parmi les lecteurs
/// présents** : un lecteur absent ne laisse pas de trou, et l'ajout à chaud prend ensuite le
/// premier port libre.
fn boot_shares(drives: &[String]) -> Vec<solon_core::vm::HostShare> {
    drives
        .iter()
        .filter(|drive| {
            let present =
                std::path::Path::new(&format!("{}:\\", drive.to_ascii_uppercase())).exists();
            if !present {
                tracing::warn!(drive, "lecteur partagé absent, ignoré");
            }
            present
        })
        .enumerate()
        .map(|(i, drive)| solon_core::vm::HostShare {
            name: drive.clone(),
            host_path: format!("{}:\\", drive.to_ascii_uppercase()).into(),
            port: 9100 + i as u32,
            read_only: false,
        })
        .collect()
}

/// Réglages du réveil à la demande, dérivés des réglages utilisateur.
fn sleep_settings(s: &Settings) -> crate::sleep::SleepSettings {
    crate::sleep::SleepSettings {
        enabled: s.sleep_enabled,
        idle: std::time::Duration::from_secs(u64::from(s.sleep_idle_minutes.max(1)) * 60),
        never: s.sleep_never.iter().cloned().collect(),
    }
}

#[cfg(test)]
mod proxy_rule_tests {
    use super::container_publishes;
    use solon_core::protocol::PortBinding;

    fn b(ip: &str, port: u16, proto: &str) -> PortBinding {
        PortBinding {
            host_ip: ip.into(),
            host_port: port,
            protocol: proto.into(),
            ..Default::default()
        }
    }

    #[test]
    fn le_conteneur_gagne_les_ports_80_et_443() {
        assert!(container_publishes(&[b("0.0.0.0", 80, "tcp")], 80));
        assert!(container_publishes(&[b("127.0.0.1", 443, "tcp")], 443));
        assert!(container_publishes(&[b("", 80, "tcp")], 80));
        // Un autre port, de l'UDP, ou une autre adresse de l'hôte ne gênent pas le mandataire.
        assert!(!container_publishes(&[b("0.0.0.0", 8080, "tcp")], 80));
        assert!(!container_publishes(&[b("0.0.0.0", 443, "udp")], 443));
        assert!(!container_publishes(&[b("192.168.1.10", 80, "tcp")], 80));
        assert!(!container_publishes(&[], 80));
    }
}
