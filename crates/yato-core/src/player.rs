//! Moteur de lecture et file d'attente.
//!
//! La sortie audio vit dans son propre thread (certaines API audio du système ne peuvent pas
//! changer de thread). Le décodage est fait par symphonia, en Rust pur.
//!
//! Deux lecteurs sont branchés sur la même sortie : pendant un fondu enchaîné, le morceau qui
//! se termine baisse sur l'un pendant que le suivant monte sur l'autre. Le reste du temps, un
//! seul joue (le lecteur « actif »).
//!
//! L'ordre de lecture est une liste d'indices de la file : dans l'ordre, ou mélangée en mode
//! aléatoire (le morceau en cours d'abord). La file elle-même ne bouge pas.
//!
//! La file d'attente (« Lire ensuite », « Ajouter à la file d'attente ») passe avant la suite
//! de la liste : chaque morceau est retiré de la file quand il démarre. Pendant qu'il joue,
//! `index` reste sur le dernier morceau de la liste, d'où la lecture reprend ensuite.

use std::{
    fs::File,
    io::BufReader,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use parking_lot::Mutex;
use rodio::{Decoder, Source};
use serde::{Deserialize, Serialize};

use crate::{
    Error, Result, SourceRegistry, StreamData, Track,
    fx::{Clock, Fx, FxSettings, FxSource},
    output::Output,
    stream::{Download, StreamHandle},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Status {
    Idle,
    Loading,
    Playing,
    Paused,
    Error,
}

/// Répétition : rien, toute la file, ou le morceau en cours.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Repeat {
    #[default]
    Off,
    All,
    One,
}

/// État du lecteur envoyé à l'interface.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub track: Option<Track>,
    pub status: Status,
    pub position: f64,
    pub duration: Option<f64>,
    pub volume: f32,
    pub index: Option<usize>,
    pub queue_len: usize,
    pub error: Option<String>,
    pub shuffle: bool,
    pub repeat: Repeat,
    /// Vitesse de lecture : l'interface affiche les durées en temps réel.
    pub speed: f32,
    /// File d'attente, dans l'ordre où elle sera jouée.
    pub up_next: Vec<QueueItem>,
    /// Suite de la liste après la file d'attente (les [`UPCOMING_MAX`] premiers).
    pub upcoming: Vec<Track>,
}

/// Morceau de la file d'attente. `key` le désigne même si la file bouge entre-temps.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueItem {
    pub key: u64,
    pub track: Track,
}

/// Nombre de morceaux de la suite de la liste envoyés à l'interface.
pub const UPCOMING_MAX: usize = 30;

/// Rechargements d'affilée d'un morceau dont le son s'est coupé, avant d'afficher une erreur.
const RECOVER_MAX: u32 = 3;
/// Une coupure plus loin que ça (en secondes) après la précédente est une nouvelle panne : on
/// recommence à compter.
const RECOVER_RESET: f64 = 10.0;

/// Pourquoi le son d'un morceau s'est arrêté (voir [`end_kind`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    /// Vraie fin : on passe à la suite.
    Natural,
    /// Coupé avant la fin : on recharge le morceau au même endroit.
    Cut,
    /// Coupé, et les rechargements n'y changent rien : erreur affichée, sans passer à la suite.
    Dead,
}

/// Le lecteur ne dit pas pourquoi il n'a plus de son : fin du morceau, ou téléchargement coupé.
///
/// `broken` : le décodeur a buté sur des données qui n'arriveront pas. `expected` : durée lue
/// dans le flux (`None` pour un fichier local, dont la durée annoncée est parfois fausse).
/// `tries` : rechargements déjà faits à cet endroit.
fn end_kind(broken: bool, position: f64, expected: Option<f64>, tries: u32) -> End {
    let left = expected.map(|d| d - position);
    if left.is_some_and(|l| l <= 2.0) {
        return End::Natural;
    }
    if broken {
        return if tries < RECOVER_MAX { End::Cut } else { End::Dead };
    }
    // Données toutes reçues mais son arrêté bien trop tôt (flux abîmé) : un seul nouvel essai,
    // puis on passe à la suite, pour ne pas rester bloqué sur un fichier défectueux.
    if tries == 0 && left.is_some_and(|l| l > 10.0) { End::Cut } else { End::Natural }
}

/// Morceau à lancer : un de la liste, le premier de la file d'attente, ou celui en cours.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    List(usize),
    Queued(u64),
    Current,
}

/// Ce qu'il faut pour reprendre l'écoute au prochain lancement.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Session {
    pub queue: Vec<Track>,
    pub index: Option<usize>,
    pub position: f64,
    pub volume: Option<f32>,
    pub shuffle: bool,
    pub repeat: Repeat,
    pub up_next: Vec<Track>,
    /// Morceau de la file d'attente qui jouait.
    pub queued: Option<Track>,
}

struct State {
    queue: Vec<Track>,
    index: Option<usize>,
    status: Status,
    volume: f32,
    duration: Option<f64>,
    error: Option<String>,
    shuffle: bool,
    repeat: Repeat,
    /// Ordre de lecture : indices de `queue`, mélangés en mode aléatoire.
    order: Vec<usize>,
    /// Session reprise : position où repartir au premier « lecture ». Pendant un chargement,
    /// position où le morceau démarrera.
    resume_at: Option<f64>,
    /// Position où le morceau en cours a démarré, en secondes : un morceau repris est ouvert
    /// déjà avancé, ce que `get_pos` de rodio ignore (il compte depuis l'ouverture).
    offset: f64,
    /// Durée du fondu enchaîné, en secondes (0 : pas de fondu).
    crossfade: f64,
    /// Un fondu enchaîné est en cours (ou en préparation).
    fading: bool,
    /// Morceau dont le fondu a échoué (impossible à charger à l'avance) : il sera chargé
    /// normalement à la fin du morceau en cours, sans retenter le fondu à chaque tick.
    no_fade_for: Option<Target>,
    /// File d'attente : jouée avant la suite de la liste.
    up_next: Vec<QueueItem>,
    next_key: u64,
    /// Morceau de la file d'attente en cours (il n'est pas dans `queue`).
    queued: Option<Track>,
    /// Durée lue dans le flux en cours (`None` : fichier local, ou durée inconnue).
    expected: Option<f64>,
    /// Rechargements d'affilée après une coupure, et position du dernier.
    recoveries: u32,
    recovered_at: f64,
    /// Saut en cours : s'il échoue (réseau coupé), c'est là qu'il faudra recharger.
    seeking_to: Option<f64>,
}

impl State {
    /// Refait l'ordre de lecture : dans l'ordre, ou mélangé avec le morceau en cours d'abord.
    fn rebuild_order(&mut self) {
        let mut order: Vec<usize> = (0..self.queue.len()).collect();
        if self.shuffle {
            shuffle(&mut order);
            if let Some(i) = self.index
                && let Some(p) = order.iter().position(|&x| x == i)
            {
                order.swap(0, p);
            }
        }
        self.order = order;
    }

    fn order_pos(&self) -> Option<usize> {
        self.index.and_then(|i| self.order.iter().position(|&x| x == i))
    }

    /// Morceau suivant dans l'ordre de lecture. `wrap` : repartir du début à la fin de la file.
    fn next_index(&self, wrap: bool) -> Option<usize> {
        match self.order_pos() {
            Some(p) if p + 1 < self.order.len() => Some(self.order[p + 1]),
            Some(_) if wrap => self.order.first().copied(),
            Some(_) => None,
            None => self.order.first().copied(),
        }
    }

    fn previous_index(&self, wrap: bool) -> Option<usize> {
        match self.order_pos()? {
            0 if wrap => self.order.last().copied(),
            0 => None,
            p => Some(self.order[p - 1]),
        }
    }

    fn current_track(&self) -> Option<&Track> {
        self.queued.as_ref().or_else(|| self.index.and_then(|i| self.queue.get(i)))
    }

    /// Suivant : le premier de la file d'attente, sinon la suite de la liste.
    fn next_target(&self, wrap: bool) -> Option<Target> {
        match self.up_next.first() {
            Some(q) => Some(Target::Queued(q.key)),
            None => self.next_index(wrap).map(Target::List),
        }
    }

    /// Précédent : depuis un morceau de la file d'attente, c'est le morceau de la liste joué
    /// juste avant.
    fn previous_target(&self, wrap: bool) -> Option<Target> {
        if self.queued.is_some() {
            return self.index.map(Target::List);
        }
        self.previous_index(wrap).map(Target::List)
    }

    /// Ce qui suit la fin naturelle du morceau en cours.
    fn after_end(&self) -> Option<Target> {
        match self.repeat {
            Repeat::One if self.current_track().is_some() => Some(Target::Current),
            r => self.next_target(r == Repeat::All),
        }
    }

    fn track_of(&self, t: Target) -> Option<Track> {
        match t {
            Target::List(i) => self.queue.get(i).cloned(),
            Target::Queued(k) => self.up_next.iter().find(|q| q.key == k).map(|q| q.track.clone()),
            Target::Current => self.current_track().cloned(),
        }
    }

    /// `track` (lu avec [`State::track_of`]) devient le morceau en cours.
    fn commit(&mut self, t: Target, track: Track) {
        match t {
            Target::List(i) => {
                self.index = Some(i);
                self.queued = None;
            }
            Target::Queued(k) => {
                self.up_next.retain(|q| q.key != k);
                self.queued = Some(track);
            }
            Target::Current => {}
        }
    }

    /// Suite de la liste après le morceau en cours (en reprenant au début en répétition).
    fn upcoming(&self, max: usize) -> Vec<Track> {
        let ids: Vec<usize> = match self.order_pos() {
            Some(p) if self.repeat == Repeat::All => self.order[p + 1..].iter().chain(&self.order[..p]).copied().take(max).collect(),
            Some(p) => self.order[p + 1..].iter().copied().take(max).collect(),
            None => self.order.iter().copied().take(max).collect(),
        };
        ids.into_iter().filter_map(|i| self.queue.get(i).cloned()).collect()
    }

    /// Ajoute des morceaux à la file d'attente : au début (« Lire ensuite ») ou à la fin.
    fn enqueue(&mut self, tracks: Vec<Track>, first: bool) {
        let items: Vec<QueueItem> = tracks
            .into_iter()
            .map(|track| {
                self.next_key += 1;
                QueueItem { key: self.next_key, track }
            })
            .collect();
        if first {
            self.up_next.splice(0..0, items);
        } else {
            self.up_next.extend(items);
        }
    }

    fn remove_queued(&mut self, key: u64) {
        self.up_next.retain(|q| q.key != key);
    }

    /// Déplace un morceau de la file d'attente à la place `to`.
    fn move_queued(&mut self, key: u64, to: usize) {
        if let Some(from) = self.up_next.iter().position(|q| q.key == key) {
            let item = self.up_next.remove(from);
            let to = to.min(self.up_next.len());
            self.up_next.insert(to, item);
        }
    }
}

/// Nombre de morceaux préparés par [`Controller::warm`].
pub const WARM_MAX: usize = 8;

pub struct Controller {
    players: [rodio::Player; 2],
    /// Flux que chaque lecteur est en train de lire.
    streams: [Mutex<Option<StreamHandle>>; 2],
    /// Pris pour confier un morceau à un lecteur ou l'arrêter : un chargement dépassé ne peut
    /// pas se glisser entre les deux. Se prend après `state`, jamais avant.
    launch: Mutex<()>,
    /// Lecteur qui joue le morceau en cours (0 ou 1).
    active: AtomicUsize,
    sources: Arc<SourceRegistry>,
    client: reqwest::Client,
    state: Mutex<State>,
    /// Incrémenté à chaque chargement : un chargement lent ne peut pas écraser un plus récent.
    generation: AtomicU64,
    /// Incrémenté pour arrêter le fondu enchaîné en cours.
    fade_generation: AtomicU64,
    /// Égaliseur, réverbération et mesure du son (pour le visualiseur).
    fx: Arc<Fx>,
    /// Position de chaque lecteur, en temps du morceau (voir [`Clock`]).
    clocks: [Arc<Clock>; 2],
    /// Vitesse de lecture (bits d'un `f32`).
    speed: std::sync::atomic::AtomicU32,
    /// Appareil de sortie (haut-parleurs, casque…).
    output: Output,
    /// Téléphone : le système a coupé la sortie (appel, Siri, AirPods passés sur un autre
    /// appareil). Elle est rouverte au prochain lancement du son.
    output_lost: std::sync::atomic::AtomicBool,
}

impl Controller {
    pub fn new(sources: Arc<SourceRegistry>, client: reqwest::Client) -> Result<Arc<Self>> {
        let (output, players) = Output::open()?;
        let volume = 0.8;
        players[0].set_volume(perceptual(volume));
        Ok(Arc::new(Self {
            players,
            streams: Default::default(),
            launch: Mutex::new(()),
            active: AtomicUsize::new(0),
            sources,
            client,
            state: Mutex::new(State {
                queue: Vec::new(),
                index: None,
                status: Status::Idle,
                volume,
                duration: None,
                error: None,
                shuffle: false,
                repeat: Repeat::Off,
                order: Vec::new(),
                resume_at: None,
                offset: 0.0,
                crossfade: 0.0,
                fading: false,
                no_fade_for: None,
                up_next: Vec::new(),
                next_key: 0,
                queued: None,
                expected: None,
                recoveries: 0,
                recovered_at: 0.0,
                seeking_to: None,
            }),
            generation: AtomicU64::new(0),
            fade_generation: AtomicU64::new(0),
            fx: Arc::new(Fx::default()),
            clocks: Default::default(),
            speed: std::sync::atomic::AtomicU32::new(1f32.to_bits()),
            output,
            output_lost: std::sync::atomic::AtomicBool::new(false),
        }))
    }

    /// Passe le son sur la sortie `id` (`None` : celle du système), sans arrêter la lecture.
    /// Si elle disparaît, le son repasse sur la sortie par défaut. Bloquant : à appeler hors
    /// du runtime async.
    pub fn set_output(&self, id: Option<String>) -> Result<()> {
        self.output.set(id)
    }

    /// Téléphone : le système vient de couper la sortie son (interruption). Elle sera
    /// rouverte, neuve, à la prochaine reprise de la lecture.
    pub fn output_interrupted(&self) {
        self.output_lost.store(true, Ordering::SeqCst);
    }

    /// Rouvre la sortie si le système l'a coupée entre-temps.
    fn revive_output(&self) {
        if self.output_lost.swap(false, Ordering::SeqCst) {
            self.output.reopen();
        }
    }

    /// Sortie qui joue en ce moment (identifiant).
    pub fn active_output(&self) -> Option<String> {
        self.output.active()
    }

    pub fn sources(&self) -> &Arc<SourceRegistry> {
        &self.sources
    }

    fn active(&self) -> usize {
        self.active.load(Ordering::SeqCst)
    }

    /// Lecteur du morceau en cours.
    fn player(&self) -> &rodio::Player {
        &self.players[self.active()]
    }

    /// Position dans le morceau en cours, en secondes (temps du morceau, quelle que soit la
    /// vitesse).
    fn position(&self, st: &State) -> f64 {
        st.offset + self.clocks[self.active()].get()
    }

    fn speed(&self) -> f32 {
        f32::from_bits(self.speed.load(Ordering::Relaxed))
    }

    pub fn snapshot(&self) -> Snapshot {
        let st = self.state.lock();
        let track = st.current_track().cloned();
        let position = match st.status {
            Status::Playing | Status::Paused => self.position(&st),
            _ => st.resume_at.unwrap_or(0.0),
        };
        Snapshot {
            track,
            status: st.status,
            position,
            duration: st.duration,
            volume: st.volume,
            index: st.index,
            queue_len: st.queue.len(),
            error: st.error.clone(),
            shuffle: st.shuffle,
            repeat: st.repeat,
            speed: self.speed(),
            up_next: st.up_next.clone(),
            upcoming: st.upcoming(UPCOMING_MAX),
        }
    }

    pub fn queue(&self) -> Vec<Track> {
        self.state.lock().queue.clone()
    }

    /// Remplace la file d'attente et joue le morceau `index`.
    pub async fn play_queue(&self, tracks: Vec<Track>, index: usize) -> Result<()> {
        {
            let mut st = self.state.lock();
            st.queue = tracks;
            st.index = Some(index);
            st.queued = None;
            st.rebuild_order();
        }
        self.load(Target::List(index)).await
    }

    /// Joue un morceau de la file. En mode aléatoire, la suite est remélangée à partir de lui.
    pub async fn play_index(&self, index: usize) -> Result<()> {
        {
            let mut st = self.state.lock();
            if st.shuffle {
                st.index = Some(index);
                st.rebuild_order();
            }
        }
        self.load(Target::List(index)).await
    }

    /// Ajoute des morceaux à la file d'attente : `first`, ils passent avant ceux déjà prévus
    /// (« Lire ensuite ») ; sinon ils vont à la fin.
    pub fn enqueue(&self, tracks: Vec<Track>, first: bool) {
        let mut st = self.state.lock();
        st.enqueue(tracks, first);
        self.prefetch_next(&st);
    }

    pub fn remove_queued(&self, key: u64) {
        let mut st = self.state.lock();
        st.remove_queued(key);
        self.prefetch_next(&st);
    }

    pub fn move_queued(&self, key: u64, to: usize) {
        let mut st = self.state.lock();
        st.move_queued(key, to);
        self.prefetch_next(&st);
    }

    pub fn clear_queued(&self) {
        let mut st = self.state.lock();
        st.up_next.clear();
        self.prefetch_next(&st);
    }

    /// Joue tout de suite un morceau de la file d'attente (il en sort).
    pub async fn play_queued(&self, key: u64) -> Result<()> {
        self.load(Target::Queued(key)).await
    }

    pub fn set_shuffle(&self, on: bool) {
        let mut st = self.state.lock();
        if st.shuffle != on {
            st.shuffle = on;
            st.rebuild_order();
        }
        self.prefetch_next(&st);
    }

    pub fn set_repeat(&self, repeat: Repeat) {
        let mut st = self.state.lock();
        st.repeat = repeat;
        self.prefetch_next(&st);
    }

    /// Durée du fondu enchaîné entre deux morceaux (0 : aucun, jusqu'à 12 s).
    pub fn set_crossfade(&self, seconds: f64) {
        self.state.lock().crossfade = seconds.clamp(0.0, 12.0);
    }

    /// Égaliseur, réverbération et vitesse : s'appliquent tout de suite, au morceau en cours.
    pub fn set_fx(&self, settings: FxSettings) {
        let s = settings.clamped();
        self.fx.set(s);
        self.speed.store(s.speed.to_bits(), Ordering::Relaxed);
        for p in &self.players {
            p.set_speed(s.speed);
        }
    }

    /// Niveau des basses, médiums, aigus et de l'ensemble (0 à 1 environ), mesuré sur le son
    /// qui part vers la sortie.
    pub fn levels(&self) -> [f32; 4] {
        self.fx.levels()
    }

    /// Prépare un morceau en arrière-plan (sans bloquer). Sans runtime tokio, ne fait rien.
    pub fn prefetch(&self, track: Track) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else { return };
        if let Ok(source) = self.sources.get(&track.source) {
            rt.spawn(async move { source.prefetch(&track).await });
        }
    }

    /// Préparation légère des morceaux affichés (les premiers [`WARM_MAX`]), un par un, en
    /// arrière-plan. Sans runtime tokio, ne fait rien.
    pub fn warm(&self, tracks: Vec<Track>) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else { return };
        let sources = self.sources.clone();
        rt.spawn(async move {
            for track in tracks.into_iter().take(WARM_MAX) {
                if let Ok(source) = sources.get(&track.source) {
                    source.warm(&track).await;
                }
            }
        });
    }

    /// Prépare le morceau qui suivra : enchaînement (ou fondu) instantané.
    fn prefetch_next(&self, st: &State) {
        if let Some(t) = st.after_end().and_then(|n| st.track_of(n)) {
            self.prefetch(t);
        }
    }

    /// Arrête le lecteur `slot`, même s'il attend des données du réseau (sinon le fil audio
    /// resterait bloqué, et le morceau suivant avec lui).
    fn silence(&self, slot: usize) {
        self.silence_for(slot, None);
    }

    /// Comme [`Controller::silence`] ; avec `generation`, ne fait rien si un chargement plus
    /// récent a pris la place (c'est son morceau à lui qui joue).
    fn silence_for(&self, slot: usize, generation: Option<u64>) {
        let _launch = self.launch.lock();
        if generation.is_some_and(|g| self.generation.load(Ordering::SeqCst) != g) {
            return;
        }
        self.players[slot].stop();
        if let Some(stream) = self.streams[slot].lock().take() {
            stream.abort();
        }
    }

    /// Confie un morceau prêt au lecteur `slot` et le lance, sauf si un chargement plus récent
    /// a pris la place.
    fn launch<S>(&self, source: S, stream: Option<StreamHandle>, slot: usize, generation: u64)
    where
        S: Source + Send + 'static,
    {
        let _launch = self.launch.lock();
        if self.generation.load(Ordering::SeqCst) != generation {
            return;
        }
        // Avant `append`, qui attend que le morceau précédent soit retiré : avec une sortie coupée
        // par le système, il attendrait pour toujours.
        self.revive_output();
        *self.streams[slot].lock() = stream;
        self.players[slot].append(FxSource::new(source, self.fx.clone(), self.clocks[slot].clone()));
        self.players[slot].play();
    }

    /// Arrête le fondu en cours : le morceau qui s'éteignait s'arrête, le nouveau passe au
    /// volume normal.
    fn cancel_fade(&self) {
        self.fade_generation.fetch_add(1, Ordering::SeqCst);
        let mut st = self.state.lock();
        if st.fading {
            st.fading = false;
            self.silence(1 - self.active());
        }
        self.player().set_volume(perceptual(st.volume));
    }

    async fn load(&self, target: Target) -> Result<()> {
        self.load_from(target, None).await
    }

    /// Charge le morceau `target` et le lance à `start` secondes (au début si `None`).
    async fn load_from(&self, target: Target, start: Option<f64>) -> Result<()> {
        let (track, generation) = {
            let mut st = self.state.lock();
            self.begin_load(&mut st, target, start)?
        };
        self.finish_load(track, generation, 0).await
    }

    /// `target` devient le morceau en cours, « en chargement ». Fait d'un bloc sous le verrou de
    /// l'état : [`Controller::tick`] ne peut pas prendre l'arrêt de l'ancien pour une fin.
    fn begin_load(&self, st: &mut State, target: Target, start: Option<f64>) -> Result<(Track, u64)> {
        let Some(track) = st.track_of(target) else {
            return Err(Error::Other("track not found in the queue".into()));
        };
        st.commit(target, track.clone());
        st.status = Status::Loading;
        st.duration = track.duration;
        st.error = None;
        st.resume_at = start;
        st.offset = 0.0;
        st.no_fade_for = None;
        st.expected = None;
        st.recoveries = 0;
        st.seeking_to = None;
        Ok((track, self.generation.fetch_add(1, Ordering::SeqCst) + 1))
    }

    /// Suite de [`Controller::begin_load`]. `retries` : nouveaux essais si le chargement échoue
    /// (après une coupure, le réseau n'est pas forcément déjà revenu).
    async fn finish_load(&self, track: Track, generation: u64, retries: u32) -> Result<()> {
        self.cancel_fade();
        let slot = self.active();
        self.silence_for(slot, Some(generation));

        let is_current = || self.generation.load(Ordering::SeqCst) == generation;
        let mut tries = 0;
        let opened = loop {
            match self.open(&track, generation, slot, true).await {
                Err(_) if tries < retries && is_current() => {
                    tries += 1;
                    tokio::time::sleep(Duration::from_secs(1 << tries)).await;
                    if !is_current() {
                        return Ok(());
                    }
                }
                r => break r,
            }
        };
        let mut st = self.state.lock();
        match opened {
            Ok(opened) => {
                if is_current() {
                    st.status = Status::Playing;
                    st.resume_at = None;
                    st.offset = opened.start;
                    st.expected = opened.expected();
                    if let Some(d) = opened.duration {
                        st.duration = Some(d.as_secs_f64());
                    }
                    self.prefetch_next(&st);
                }
                Ok(())
            }
            Err(e) => {
                if is_current() {
                    st.status = Status::Error;
                    st.error = Some(e.to_string());
                }
                Err(e)
            }
        }
    }

    /// Charge `track` dans le lecteur `slot` et le lance. `resume` : démarrer à la position
    /// `resume_at` de l'état (relue au dernier moment : l'utilisateur a pu la changer).
    /// Ne touche pas à l'état : c'est à l'appelant de dire ce qui joue.
    ///
    /// L'avance se fait sur le décodeur, avant de le confier au lecteur : un saut demandé au
    /// lecteur s'exécute dans le fil audio, qui attendrait (tout le son figé, les deux lecteurs
    /// compris) que le téléchargement atteigne ce point.
    async fn open(&self, track: &Track, generation: u64, slot: usize, resume: bool) -> Result<Opened> {
        let t0 = std::time::Instant::now();
        let data = self.sources.get(&track.source)?.resolve(track).await?;
        crate::timing::step("lecteur : source résolue", t0);
        let is_current = || self.generation.load(Ordering::SeqCst) == generation;
        let stale = Opened { duration: None, start: 0.0, streamed: false };
        // Relue juste avant de construire le décodeur, puis encore après : un saut demandé pendant
        // le chargement doit l'emporter.
        let asked = || if resume { self.state.lock().resume_at.filter(|&p| p > 1.0) } else { None };

        // Construire le décodeur peut lire le début du fichier : on le fait hors du thread async.
        let (duration, start, streamed) = match data {
            StreamData::File(path) => {
                let start = asked();
                let (decoder, started) = tokio::task::spawn_blocking(move || decode_file(&path).map(|d| seek_to(d, start)))
                    .await
                    .map_err(|e| Error::Other(e.to_string()))??;
                if !is_current() {
                    return Ok(stale);
                }
                let (decoder, started) = reseek(decoder, started, start, asked()).await?;
                let d = decoder.total_duration();
                self.launch(decoder, None, slot, generation);
                (d, started, false)
            }
            StreamData::Http { .. } | StreamData::Buffered { .. } => {
                let (download, hint) = match data {
                    StreamData::Http { url, ranged_len, hint, user_agent } => {
                        (Download::http(&self.client, &url, ranged_len, user_agent).await?, hint)
                    }
                    StreamData::Buffered { download, hint } => (download, hint),
                    StreamData::File(_) => unreachable!(),
                };
                let reader = download.reader().await?;
                let stream = reader.handle();
                if !is_current() {
                    return Ok(stale);
                }
                let start = asked();
                let (decoder, started) = tokio::task::spawn_blocking(move || {
                    let mut reader = reader;
                    let len = reader.total_len();
                    let decoder = {
                        // m4a de YouTube : ouvrir sans attendre la fin du téléchargement.
                        let _quick = reader.quick_open_mp4();
                        let mut b = Decoder::builder().with_data(reader).with_seekable(true);
                        if let Some(len) = len {
                            b = b.with_byte_len(len);
                        }
                        if let Some(hint) = hint {
                            b = b.with_hint(hint);
                        }
                        b.build().map_err(|e| Error::Decode(e.to_string()))?
                    };
                    // Ouverture rapide terminée : l'avance lit le vrai fichier (et attend, ici,
                    // que le téléchargement y arrive).
                    Ok::<_, Error>(seek_to(decoder, start))
                })
                .await
                .map_err(|e| Error::Other(e.to_string()))??;
                crate::timing::step("lecteur : décodeur prêt (depuis le clic)", t0);
                if !is_current() {
                    return Ok(stale);
                }
                let (decoder, started) = reseek(decoder, started, start, asked()).await?;
                let d = decoder.total_duration();
                // Coupé pendant l'ouverture : le décodeur serait revenu au début du morceau.
                if stream.broken() {
                    return Err(Error::Other("the download was interrupted".into()));
                }
                self.launch(decoder, Some(stream), slot, generation);
                (d, started, true)
            }
        };
        if !is_current() {
            return Ok(stale);
        }
        crate::timing::step(&format!("lecteur : « {} » lancé (total depuis le clic)", track.title), t0);
        Ok(Opened { duration, start, streamed })
    }

    /// Met en pause, y compris un morceau en cours de chargement : il ne démarrera pas, et
    /// « lecture » le relancera à la même position. Renvoie `false` si rien ne jouait.
    pub async fn pause(&self) -> Result<bool> {
        {
            let mut st = self.state.lock();
            match st.status {
                Status::Playing => {}
                Status::Loading => {
                    st.status = Status::Idle;
                    st.resume_at = Some(st.resume_at.unwrap_or(0.0));
                    self.generation.fetch_add(1, Ordering::SeqCst);
                    return Ok(true);
                }
                _ => return Ok(false),
            }
        }
        self.toggle().await?;
        Ok(true)
    }

    pub async fn toggle(&self) -> Result<()> {
        let status = self.state.lock().status;
        match status {
            Status::Playing => {
                // Annule aussi un fondu en préparation : en arrivant, il relancerait le son.
                {
                    let mut st = self.state.lock();
                    st.status = Status::Paused;
                    self.generation.fetch_add(1, Ordering::SeqCst);
                }
                self.cancel_fade();
                self.player().pause();
            }
            Status::Paused => {
                self.revive_output();
                self.player().play();
                self.state.lock().status = Status::Playing;
            }
            Status::Idle | Status::Error => {
                // Session reprise : on repart où l'on s'était arrêté.
                let resume = self.state.lock().resume_at.take();
                let start = {
                    let st = self.state.lock();
                    if st.current_track().is_some() {
                        Some(Target::Current)
                    } else {
                        st.next_target(false)
                    }
                };
                if let Some(t) = start {
                    self.load_from(t, resume).await?;
                }
            }
            Status::Loading => {}
        }
        Ok(())
    }

    /// « Suivant » demandé par l'utilisateur : en répétition, la file reboucle.
    pub async fn next(&self) -> Result<()> {
        let next = {
            let st = self.state.lock();
            st.next_target(st.repeat != Repeat::Off)
        };
        match next {
            Some(t) => self.load(t).await,
            None => {
                self.stop();
                Ok(())
            }
        }
    }

    /// Fin naturelle du morceau : répétition du morceau, suivant, ou fin de la file.
    async fn advance(&self) -> Result<()> {
        let next = self.state.lock().after_end();
        match next {
            Some(t) => self.load(t).await,
            None => {
                self.stop();
                Ok(())
            }
        }
    }

    pub async fn previous(&self) -> Result<()> {
        // Comme sur tous les lecteurs : au-delà de 3 s, « précédent » revient au début du morceau.
        if self.position(&self.state.lock()) > 3.0 {
            return self.seek(0.0);
        }
        let prev = {
            let st = self.state.lock();
            st.previous_target(st.repeat != Repeat::Off)
        };
        match prev {
            Some(t) => self.load(t).await,
            None => self.seek(0.0),
        }
    }

    pub fn stop(&self) {
        {
            // D'abord l'état : sinon `tick` pourrait prendre cet arrêt pour une fin de morceau.
            let mut st = self.state.lock();
            st.status = Status::Idle;
            self.generation.fetch_add(1, Ordering::SeqCst);
        }
        self.cancel_fade();
        self.silence(self.active());
    }

    pub fn seek(&self, seconds: f64) -> Result<()> {
        {
            let mut st = self.state.lock();
            // Rien ne joue encore : le morceau démarrera à cette position.
            if st.status == Status::Loading
                || (matches!(st.status, Status::Idle | Status::Error) && st.resume_at.is_some())
            {
                st.resume_at = Some(seconds.max(0.0));
                return Ok(());
            }
        }
        self.cancel_fade();
        self.state.lock().seeking_to = Some(seconds.max(0.0));
        // Le changement de vitesse de rodio multiplie la position demandée par la vitesse
        // (il la prend pour du temps écoulé) : on la divise d'abord, pour que le décodeur
        // arrive bien à `seconds` dans le morceau.
        let slot = self.active();
        let sought = self.players[slot].try_seek(Duration::from_secs_f64(seconds.max(0.0) / f64::from(self.speed())));
        if let Err(e) = sought {
            // Réseau coupé : `tick` rechargera le morceau à l'endroit demandé. Sinon, la lecture
            // continue où elle était.
            if !self.streams[slot].lock().as_ref().is_some_and(StreamHandle::broken) {
                self.state.lock().seeking_to = None;
            }
            return Err(Error::Decode(e.to_string()));
        }
        // Après un saut, la position compte depuis le début du morceau.
        let mut st = self.state.lock();
        st.offset = 0.0;
        st.seeking_to = None;
        Ok(())
    }

    pub fn set_volume(&self, volume: f32) {
        let v = volume.clamp(0.0, 1.0);
        let mut st = self.state.lock();
        st.volume = v;
        // Pendant un fondu, c'est lui qui règle les deux lecteurs (il relit ce volume).
        if !st.fading {
            self.player().set_volume(perceptual(v));
        }
    }

    /// À appeler régulièrement (4 fois par seconde) : enchaîne les morceaux, et lance le fondu
    /// enchaîné quelques secondes avant la fin.
    pub async fn tick(self: &Arc<Self>) {
        enum Action {
            Ended,
            Reload(Track, u64, Duration),
            Fade(Target, u64),
        }
        let action = {
            let mut st = self.state.lock();
            if st.status != Status::Playing || st.fading {
                None
            } else if self.player().empty() {
                self.on_silence(&mut st).map_or(Some(Action::Ended), |reload| {
                    reload.map(|(track, generation, wait)| Action::Reload(track, generation, wait))
                })
            } else if st.crossfade > 0.0 && st.repeat != Repeat::One {
                let remaining = st.duration.map(|d| d - self.position(&st));
                let long_enough = st.duration.is_some_and(|d| d > st.crossfade * 3.0);
                match (remaining, st.next_target(st.repeat == Repeat::All)) {
                    (Some(r), Some(n)) if long_enough && r <= st.crossfade && st.no_fade_for != Some(n) => {
                        st.fading = true;
                        Some(Action::Fade(n, self.generation.fetch_add(1, Ordering::SeqCst) + 1))
                    }
                    _ => None,
                }
            } else {
                None
            }
        };
        match action {
            Some(Action::Ended) => {
                let _ = self.advance().await;
            }
            Some(Action::Reload(track, generation, wait)) => {
                // À part : recharger peut prendre du temps, et `tick` doit continuer à tourner.
                let this = self.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(wait).await;
                    let _ = this.finish_load(track, generation, RECOVER_MAX - 1).await;
                });
            }
            Some(Action::Fade(next, generation)) => self.crossfade_to(next, generation).await,
            None => {}
        }
    }

    /// Le lecteur n'a plus de son. `None` : le morceau est fini. `Some(Some(…))` : il a été
    /// coupé, à recharger (morceau, génération, attente avant d'essayer). `Some(None)` : coupé pour de
    /// bon, l'erreur est affichée et « lecture » réessaiera au même endroit.
    #[allow(clippy::type_complexity)]
    fn on_silence(&self, st: &mut State) -> Option<Option<(Track, u64, Duration)>> {
        let broken = self.streams[self.active()].lock().as_ref().is_some_and(StreamHandle::broken);
        let position = match st.seeking_to.take() {
            Some(p) if broken => p,
            _ => self.position(st),
        };
        let tries = if (position - st.recovered_at).abs() > RECOVER_RESET { 0 } else { st.recoveries };
        match end_kind(broken, position, st.expected, tries) {
            End::Natural => {
                st.status = Status::Idle;
                None
            }
            End::Cut => {
                crate::timing::step(&format!("lecteur : son coupé à {position:.1} s, rechargement"), std::time::Instant::now());
                let (duration, loaded) = (st.duration, self.begin_load(st, Target::Current, Some(position)));
                let (track, generation) = loaded.ok()?;
                st.duration = duration.or(st.duration);
                st.recoveries = tries + 1;
                st.recovered_at = position;
                // Tout de suite la première fois, puis en laissant au réseau le temps de revenir.
                let wait = if tries == 0 { Duration::ZERO } else { Duration::from_secs(1 << (tries + 1)) };
                Some(Some((track, generation, wait)))
            }
            End::Dead => {
                st.status = Status::Error;
                st.error = Some("the download was interrupted".into());
                st.resume_at = Some(position);
                Some(None)
            }
        }
    }

    /// Fondu enchaîné : le morceau `next` démarre sur l'autre lecteur, monte pendant que
    /// l'actuel baisse (courbes à puissance constante : le volume perçu ne creuse pas), puis
    /// l'ancien s'arrête. Il devient aussitôt « le morceau en cours ».
    async fn crossfade_to(self: &Arc<Self>, next: Target, generation: u64) {
        let (from, to) = (self.active(), 1 - self.active());
        let Some(track) = self.state.lock().track_of(next) else {
            self.state.lock().fading = false;
            return;
        };
        self.silence_for(to, Some(generation));
        self.players[to].set_volume(0.0);

        let opened = self.open(&track, generation, to, false).await;
        // Vérifié sous le verrou de l'état : une pause ne peut pas se glisser avant qu'on le modifie.
        let mut st = self.state.lock();
        if self.generation.load(Ordering::SeqCst) != generation {
            // L'utilisateur a changé de morceau ou mis en pause entre-temps : `cancel_fade` a
            // déjà arrêté ce lecteur.
            return;
        }
        let opened = match opened {
            Ok(o) => o,
            Err(_) => {
                st.fading = false;
                st.no_fade_for = Some(next);
                return;
            }
        };
        let (seconds, fade) = {
            self.active.store(to, Ordering::SeqCst);
            st.commit(next, track.clone());
            st.offset = 0.0;
            st.duration = opened.duration.map(|d| d.as_secs_f64()).or(track.duration);
            st.expected = opened.expected();
            st.recoveries = 0;
            st.seeking_to = None;
            st.status = Status::Playing;
            st.error = None;
            st.no_fade_for = None;
            self.prefetch_next(&st);
            let fade = self.fade_generation.fetch_add(1, Ordering::SeqCst) + 1;
            let seconds = st.crossfade.max(0.5);
            drop(st);
            (seconds, fade)
        };

        let this = self.clone();
        tokio::spawn(async move {
            const STEP: Duration = Duration::from_millis(30);
            let steps = ((seconds / STEP.as_secs_f64()) as u32).max(1);
            for k in 1..=steps {
                tokio::time::sleep(STEP).await;
                if this.fade_generation.load(Ordering::SeqCst) != fade {
                    return; // annulé : `cancel_fade` a déjà remis les lecteurs en ordre
                }
                let t = f64::from(k) / f64::from(steps);
                let v = perceptual(this.state.lock().volume);
                let angle = t * std::f64::consts::FRAC_PI_2;
                this.players[from].set_volume(v * angle.cos() as f32);
                this.players[to].set_volume(v * angle.sin() as f32);
            }
            let mut st = this.state.lock();
            if this.fade_generation.load(Ordering::SeqCst) == fade {
                st.fading = false;
                this.silence(from);
                this.players[to].set_volume(perceptual(st.volume));
            }
        });
    }

    /// L'écoute en cours, à garder pour le prochain lancement.
    pub fn session(&self) -> Session {
        let snap = self.snapshot();
        let st = self.state.lock();
        Session {
            queue: st.queue.clone(),
            index: st.index,
            position: snap.position,
            volume: Some(st.volume),
            shuffle: st.shuffle,
            repeat: st.repeat,
            up_next: st.up_next.iter().map(|q| q.track.clone()).collect(),
            queued: st.queued.clone(),
        }
    }

    /// Reprend une écoute enregistrée, sans lancer le son : le morceau s'affiche, et
    /// « lecture » repart à la position enregistrée.
    pub fn restore(&self, s: Session) {
        if let Some(v) = s.volume {
            self.set_volume(v);
        }
        let mut st = self.state.lock();
        st.index = s.index.filter(|&i| i < s.queue.len());
        st.queue = s.queue;
        st.queued = s.queued;
        st.up_next.clear();
        st.enqueue(s.up_next, false);
        st.duration = st.current_track().and_then(|t| t.duration);
        st.shuffle = s.shuffle;
        st.repeat = s.repeat;
        st.resume_at = st.current_track().map(|_| s.position.max(0.0));
        st.status = Status::Idle;
        st.rebuild_order();
    }
}

/// Mélange de Fisher-Yates, avec un petit générateur (xorshift) amorcé par l'horloge : pas
/// besoin d'un hasard cryptographique pour mélanger une playlist.
fn shuffle(v: &mut [usize]) {
    let mut x = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9E37_79B9_7F4A_7C15)
        | 1;
    for i in (1..v.len()).rev() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        v.swap(i, (x % (i as u64 + 1)) as usize);
    }
}

/// L'oreille perçoit le volume de façon logarithmique : une courbe au carré rend le curseur naturel.
fn perceptual(v: f32) -> f32 {
    v * v
}

/// Ce que [`Controller::open`] a lancé.
struct Opened {
    /// Durée lue dans le fichier.
    duration: Option<Duration>,
    /// Position de départ, en secondes.
    start: f64,
    /// Lu depuis le réseau (et non un fichier local).
    streamed: bool,
}

impl Opened {
    /// Durée à laquelle comparer la position quand le son s'arrête (voir [`end_kind`]).
    fn expected(&self) -> Option<f64> {
        self.duration.filter(|_| self.streamed).map(|d| d.as_secs_f64())
    }
}

/// Avance le décodeur à `start` secondes. Renvoie la position de départ (0 si l'avance échoue :
/// le morceau part du début plutôt que pas du tout).
fn seek_to<S: Source>(mut decoder: S, start: Option<f64>) -> (S, f64) {
    let started = match start {
        Some(p) if decoder.try_seek(Duration::from_secs_f64(p)).is_ok() => p,
        Some(_) => {
            let _ = decoder.try_seek(Duration::ZERO);
            0.0
        }
        None => 0.0,
    };
    (decoder, started)
}

/// Refait l'avance si la position demandée a changé pendant l'ouverture du décodeur.
async fn reseek<S: Source + Send + 'static>(decoder: S, started: f64, start: Option<f64>, asked: Option<f64>) -> Result<(S, f64)> {
    if asked == start {
        return Ok((decoder, started));
    }
    tokio::task::spawn_blocking(move || seek_to(decoder, Some(asked.unwrap_or(0.0))))
        .await
        .map_err(|e| Error::Other(e.to_string()))
}

fn decode_file(path: &Path) -> Result<Decoder<BufReader<File>>> {
    let file = File::open(path)?;
    let len = file.metadata()?.len();
    let mut b = Decoder::builder()
        .with_data(BufReader::with_capacity(256 * 1024, file))
        .with_byte_len(len)
        .with_seekable(true);
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        b = b.with_hint(ext);
    }
    b.build().map_err(|e| Error::Decode(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(len: usize, index: usize, shuffle: bool) -> State {
        let track = |i: usize| Track {
            id: format!("t{i}"), source: "local".into(), title: String::new(), artist: String::new(), album: None, album_id: None,
            duration: None, track_number: None, disc_number: None, artwork: None, has_cover: false,
            location: crate::Location::Remote { remote_id: String::new() }, artists: Vec::new(), explicit: None,
        };
        let mut st = State {
            queue: (0..len).map(track).collect(), index: Some(index), status: Status::Idle, volume: 1.0, duration: None,
            error: None, shuffle, repeat: Repeat::Off, order: Vec::new(), resume_at: None, offset: 0.0, crossfade: 0.0, fading: false,
            no_fade_for: None, up_next: Vec::new(), next_key: 0, queued: None, expected: None, recoveries: 0, recovered_at: 0.0,
            seeking_to: None,
        };
        st.rebuild_order();
        st
    }

    fn extra(id: &str) -> Track {
        let mut t = state(1, 0, false).queue.remove(0);
        t.id = id.into();
        t
    }

    /// Joue ce qui suit, comme le ferait le lecteur, et renvoie l'identifiant du morceau.
    fn go(st: &mut State, t: Target) -> String {
        let track = st.track_of(t).expect("morceau");
        st.commit(t, track.clone());
        track.id
    }

    #[test]
    fn queue_plays_before_the_list_then_the_list_resumes() {
        let mut st = state(4, 1, false);
        st.enqueue(vec![extra("a"), extra("b")], false);
        st.enqueue(vec![extra("n")], true);
        let mut played = Vec::new();
        while let Some(t) = st.next_target(false) {
            played.push(go(&mut st, t));
        }
        assert_eq!(played, ["n", "a", "b", "t2", "t3"]);
        assert!(st.up_next.is_empty());
    }

    #[test]
    fn previous_from_a_queued_track_returns_to_the_list() {
        let mut st = state(3, 1, false);
        st.enqueue(vec![extra("a")], false);
        let t = st.next_target(false).unwrap();
        assert_eq!(go(&mut st, t), "a");
        assert_eq!(st.current_track().unwrap().id, "a");
        assert_eq!(st.previous_target(false), Some(Target::List(1)));
        // Répéter le morceau : celui de la file d'attente rejoue.
        st.repeat = Repeat::One;
        assert_eq!(st.after_end(), Some(Target::Current));
    }

    #[test]
    fn queue_can_be_edited() {
        let mut st = state(2, 0, false);
        st.enqueue(vec![extra("a"), extra("b"), extra("c")], false);
        let keys: Vec<u64> = st.up_next.iter().map(|q| q.key).collect();
        st.move_queued(keys[2], 0);
        st.remove_queued(keys[0]);
        let ids: Vec<&str> = st.up_next.iter().map(|q| q.track.id.as_str()).collect();
        assert_eq!(ids, ["c", "b"]);
        st.move_queued(keys[2], 99);
        let ids: Vec<&str> = st.up_next.iter().map(|q| q.track.id.as_str()).collect();
        assert_eq!(ids, ["b", "c"]);
    }

    #[test]
    fn queue_ignores_shuffle_and_wraps_with_repeat_all() {
        let mut st = state(20, 19, true);
        st.enqueue(vec![extra("a")], false);
        assert_eq!(st.next_target(true), Some(Target::Queued(st.up_next[0].key)));
        let t = st.next_target(true).unwrap();
        go(&mut st, t);
        // Après la file d'attente : la suite de l'ordre mélangé.
        let expected = st.next_index(true).map(Target::List);
        assert_eq!(st.next_target(true), expected);
        assert!(expected.is_some());
        st.repeat = Repeat::All;
        assert_eq!(st.upcoming(100).len(), 19);
    }

    #[test]
    fn a_cut_song_is_reloaded_not_skipped() {
        let d = Some(200.0);
        assert_eq!(end_kind(true, 63.0, d, 0), End::Cut);
        assert_eq!(end_kind(true, 63.0, None, 0), End::Cut);
        assert_eq!(end_kind(true, 63.0, d, RECOVER_MAX), End::Dead);
        // Il ne manquait que la toute fin.
        assert_eq!(end_kind(true, 199.0, d, 0), End::Natural);
        // Vraie fin, durée exacte, approximative ou inconnue (fichier local).
        assert_eq!(end_kind(false, 200.0, d, 0), End::Natural);
        assert_eq!(end_kind(false, 195.0, d, 0), End::Natural);
        assert_eq!(end_kind(false, 63.0, None, 0), End::Natural);
        // Flux abîmé : un essai, pas une boucle.
        assert_eq!(end_kind(false, 63.0, d, 0), End::Cut);
        assert_eq!(end_kind(false, 63.0, d, 1), End::Natural);
    }

    #[test]
    fn plays_in_order_and_wraps_only_when_asked() {
        let st = state(3, 1, false);
        assert_eq!(st.next_index(false), Some(2));
        assert_eq!(st.previous_index(false), Some(0));
        let st = state(3, 2, false);
        assert_eq!(st.next_index(false), None);
        assert_eq!(st.next_index(true), Some(0));
        let st = state(3, 0, false);
        assert_eq!(st.previous_index(true), Some(2));
    }

    #[test]
    fn shuffle_starts_from_the_current_track_and_visits_everything() {
        let mut st = state(50, 17, true);
        assert_eq!(st.order[0], 17);
        let mut seen = vec![17];
        while let Some(n) = st.next_index(false) {
            seen.push(n);
            st.index = Some(n);
        }
        seen.sort();
        assert_eq!(seen, (0..50).collect::<Vec<_>>());
    }
}
