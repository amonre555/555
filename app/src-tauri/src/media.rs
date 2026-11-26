//! Contrôles multimédia du système : touches du clavier (lecture, suivant…), panneau multimédia
//! de Windows (avec titre, artiste et pochette), MPRIS sous Linux, « À l'écoute » sous macOS
//! (souvlaki) et iOS (module `ios` plus bas : écran verrouillé, Dynamic Island, Centre de
//! contrôle, écouteurs, voiture).
//!
//! Les contrôles vivent dans leur propre thread (l'API Windows n'aime pas changer de thread).
//! Il reçoit les états du lecteur et renvoie les commandes de l'utilisateur au contrôleur.

#[cfg_attr(target_os = "ios", allow(unused_imports))]
use std::{
    ffi::c_void,
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
    time::Duration,
};

use yato_core::{Controller, Snapshot, Status};

use crate::cover::cover_url;
#[cfg_attr(target_os = "ios", allow(unused_imports))]
use souvlaki::{
    MediaControlEvent, MediaControls, MediaMetadata, MediaPlayback, MediaPosition, PlatformConfig,
    SeekDirection,
};

/// Lance les contrôles. Renvoie le canal où envoyer chaque nouvel état du lecteur.
/// `hwnd` : fenêtre principale (obligatoire sous Windows).
pub fn spawn(hwnd: Option<*mut c_void>, cover_dir: PathBuf, controller: Arc<Controller>) -> Option<mpsc::Sender<Snapshot>> {
    let (tx, rx) = mpsc::channel::<Snapshot>();
    let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel::<MediaControlEvent>();
    #[cfg(not(target_os = "ios"))]
    let hwnd = hwnd.map(|h| h as usize); // un pointeur brut ne peut pas changer de thread
    #[cfg(not(target_os = "ios"))]
    let config = move || PlatformConfig {
        display_name: "555",
        dbus_name: "yato",
        hwnd: hwnd.map(|h| h as *mut c_void),
    };
    #[cfg(target_os = "ios")]
    let _ = hwnd;

    // iPhone : les commandes (lecture, suivant…) s'enregistrent depuis le fil principal, comme
    // Apple le demande (on y est : appelé pendant le démarrage de l'appli).
    #[cfg(target_os = "ios")]
    let attached = ios::Controls::attach(events_tx);
    let gate = Arc::new(Gate::default());
    #[cfg(target_os = "ios")]
    ios::follow_session(controller.clone(), gate.clone());

    std::thread::Builder::new()
        .name("yato-media-controls".into())
        .spawn(move || {
            #[cfg(target_os = "ios")]
            let mut controls = attached;
            #[cfg(not(target_os = "ios"))]
            let mut controls = {
                let Ok(mut controls) = MediaControls::new(config()) else { return };
                if controls.attach(move |e| { let _ = events_tx.send(e); }).is_err() {
                    return;
                }
                controls
            };
            let mut shown = Shown::default();
            for snap in rx {
                shown.update(&mut controls, &snap, &cover_dir);
            }
        })
        .ok()?;

    // Commandes de l'utilisateur → contrôleur.
    tauri::async_runtime::spawn(async move {
        while let Some(event) = events_rx.recv().await {
            let _turn = gate.turn.lock().await;
            // Écouteurs retirés : iOS envoie aussi « lecture / pause », qui relancerait le son
            // sur le haut-parleur juste après notre pause.
            if matches!(event, MediaControlEvent::Toggle | MediaControlEvent::Play) && gate.just_lost_headphones() {
                continue;
            }
            let snap = controller.snapshot();
            let _ = match event {
                MediaControlEvent::Toggle => controller.toggle().await,
                MediaControlEvent::Play if snap.status != Status::Playing => controller.toggle().await,
                MediaControlEvent::Pause if snap.status == Status::Playing => controller.toggle().await,
                MediaControlEvent::Next => controller.next().await,
                MediaControlEvent::Previous => controller.previous().await,
                MediaControlEvent::Stop => {
                    controller.stop();
                    Ok(())
                }
                MediaControlEvent::SetPosition(MediaPosition(p)) => seek(&controller, p.as_secs_f64()).await,
                MediaControlEvent::SeekBy(dir, d) => seek(&controller, offset(snap.position, dir, d)).await,
                MediaControlEvent::Seek(dir) => {
                    seek(&controller, offset(snap.position, dir, Duration::from_secs(10))).await
                }
                _ => Ok(()),
            };
        }
    });
    Some(tx)
}

/// Commandes de l'utilisateur et événements du système (iPhone) traités un par un : deux
/// « lecture / pause » presque simultanés ne s'annulent pas.
#[derive(Default)]
struct Gate {
    turn: tokio::sync::Mutex<()>,
    /// Moment où les écouteurs ont disparu (retirés des oreilles, débranchés, rangés).
    headphones_lost: parking_lot::Mutex<Option<std::time::Instant>>,
}

impl Gate {
    fn just_lost_headphones(&self) -> bool {
        self.headphones_lost.lock().is_some_and(|t| t.elapsed() < Duration::from_secs(2))
    }
}

fn offset(pos: f64, dir: SeekDirection, d: Duration) -> f64 {
    match dir {
        SeekDirection::Forward => pos + d.as_secs_f64(),
        SeekDirection::Backward => (pos - d.as_secs_f64()).max(0.0),
    }
}

async fn seek(c: &Arc<Controller>, to: f64) -> yato_core::Result<()> {
    let c = c.clone();
    tauri::async_runtime::spawn_blocking(move || c.seek(to))
        .await
        .map_err(|e| yato_core::Error::Other(e.to_string()))?
}

#[cfg(not(target_os = "ios"))]
type Controls = MediaControls;
#[cfg(target_os = "ios")]
type Controls = ios::Controls;

/// Ce qui est actuellement affiché par le système, pour ne lui envoyer que les changements.
#[derive(Default)]
struct Shown {
    track_id: Option<String>,
    /// Durée envoyée : souvent inconnue au changement de morceau, elle arrive un peu après.
    duration: Option<f64>,
    /// Pochette du morceau en cours (sur iPhone, un fichier téléchargé : on ne le refait pas).
    cover: Option<String>,
    status: Option<Status>,
    /// Position attendue (position affichée + temps écoulé) pour repérer les sauts.
    position: f64,
}

impl Shown {
    fn update(&mut self, controls: &mut Controls, snap: &Snapshot, cover_dir: &Path) {
        let id = snap.track.as_ref().map(|t| t.id.clone());
        let duration = snap.duration.or(snap.track.as_ref().and_then(|t| t.duration)).filter(|d| *d > 0.0);
        let new_track = id != self.track_id;
        if new_track || duration != self.duration {
            match &snap.track {
                Some(t) => {
                    if new_track {
                        let cover = cover_url(t, cover_dir);
                        #[cfg(target_os = "ios")]
                        let cover = cover.and_then(|url| crate::cover::local_cover(&url, cover_dir));
                        self.cover = cover;
                    }
                    let _ = controls.set_metadata(MediaMetadata {
                        title: Some(&t.title),
                        artist: Some(&t.artist),
                        album: t.album.as_deref(),
                        cover_url: self.cover.as_deref(),
                        duration: duration.map(Duration::from_secs_f64),
                    });
                }
                None => {
                    self.cover = None;
                    let _ = controls.set_metadata(MediaMetadata::default());
                }
            }
            self.track_id = id;
            self.duration = duration;
            self.status = None; // forcer la mise à jour de l'état
        }

        // L'état envoyé ~4 fois par seconde : on ne prévient le système qu'en cas de
        // changement d'état ou de saut (avance rapide).
        let jumped = (snap.position - self.position).abs() > 1.5;
        if Some(snap.status) != self.status || jumped {
            let progress = Some(MediaPosition(Duration::from_secs_f64(snap.position.max(0.0))));
            let playback = match snap.status {
                Status::Playing => MediaPlayback::Playing { progress },
                Status::Paused | Status::Loading => MediaPlayback::Paused { progress },
                Status::Idle | Status::Error => MediaPlayback::Stopped,
            };
            let _ = controls.set_playback(playback);
            self.status = Some(snap.status);
        }
        self.position = snap.position;
    }
}


/// iPhone : « À l'écoute » écrit directement avec MediaPlayer, comme Apple le décrit.
///
/// souvlaki est fait pour macOS : sur iOS il donne l'état par `playbackState` (ignoré par iOS,
/// qui se fie à la vitesse de lecture), complète le dictionnaire par petits bouts depuis plusieurs
/// fils à la fois (les bouts se marchent dessus : pochette, temps ou vitesse disparaissent) et
/// crée la pochette avec une méthode abandonnée depuis iOS 10. Ici, à chaque changement, on
/// envoie le dictionnaire complet (titre, durée, position, vitesse, pochette) depuis le fil
/// principal.
#[cfg(target_os = "ios")]
mod ios {
    use std::{cell::RefCell, ffi::CString};

    use block2::RcBlock;
    use dispatch2::DispatchQueue;
    use objc2::{
        encode::{Encode, Encoding, RefEncode},
        msg_send,
        rc::{Retained, autoreleasepool},
        runtime::{AnyClass, AnyObject, Bool},
    };
    use souvlaki::{MediaControlEvent, MediaMetadata, MediaPlayback, MediaPosition};
    use tokio::sync::mpsc::UnboundedSender;

    #[link(name = "MediaPlayer", kind = "framework")]
    unsafe extern "C" {
        static MPMediaItemPropertyTitle: *mut AnyObject;
        static MPMediaItemPropertyArtist: *mut AnyObject;
        static MPMediaItemPropertyAlbumTitle: *mut AnyObject;
        static MPMediaItemPropertyArtwork: *mut AnyObject;
        static MPMediaItemPropertyPlaybackDuration: *mut AnyObject;
        static MPNowPlayingInfoPropertyElapsedPlaybackTime: *mut AnyObject;
        static MPNowPlayingInfoPropertyPlaybackRate: *mut AnyObject;
        static MPNowPlayingInfoPropertyDefaultPlaybackRate: *mut AnyObject;
        static MPNowPlayingInfoPropertyMediaType: *mut AnyObject;
    }

    /// MPNowPlayingInfoMediaTypeAudio : de la musique, pas une vidéo.
    const MEDIA_TYPE_AUDIO: usize = 1;
    /// MPNowPlayingPlaybackState.
    const PLAYING: usize = 1;
    const PAUSED: usize = 2;
    /// MPRemoteCommandHandlerStatusSuccess / NoActionableNowPlayingItem.
    const HANDLED: isize = 0;
    const NOTHING_PLAYING: isize = 110;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGSize {
        width: f64,
        height: f64,
    }
    unsafe impl Encode for CGSize {
        const ENCODING: Encoding = Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]);
    }
    unsafe impl RefEncode for CGSize {
        const ENCODING_REF: Encoding = Encoding::Pointer(&Self::ENCODING);
    }

    /// Ce qu'affiche l'écran verrouillé, gardé côté Rust et renvoyé en entier à chaque fois.
    #[derive(Clone, Default)]
    struct Info {
        track: bool,
        title: String,
        artist: String,
        album: Option<String>,
        duration: Option<f64>,
        /// Fichier local de la pochette (iOS ne lit pas les adresses web).
        cover: Option<String>,
        elapsed: f64,
        playing: bool,
    }

    pub struct Controls {
        info: Info,
    }

    impl Controls {
        /// À appeler depuis le fil principal.
        pub fn attach(events: UnboundedSender<MediaControlEvent>) -> Self {
            unsafe { register_commands(events) };
            Self { info: Info::default() }
        }

        pub fn set_metadata(&mut self, m: MediaMetadata) -> Result<(), ()> {
            let info = &mut self.info;
            info.track = m.title.is_some();
            info.title = m.title.unwrap_or_default().to_owned();
            info.artist = m.artist.unwrap_or_default().to_owned();
            info.album = m.album.filter(|a| !a.is_empty()).map(str::to_owned);
            info.duration = m.duration.map(|d| d.as_secs_f64());
            info.cover = m.cover_url.map(|u| u.strip_prefix("file://").unwrap_or(u).to_owned());
            self.publish();
            Ok(())
        }

        pub fn set_playback(&mut self, p: MediaPlayback) -> Result<(), ()> {
            let (playing, progress) = match p {
                MediaPlayback::Playing { progress } => (true, progress),
                MediaPlayback::Paused { progress } => (false, progress),
                MediaPlayback::Stopped => (false, None),
            };
            self.info.playing = playing;
            if let Some(MediaPosition(d)) = progress {
                self.info.elapsed = d.as_secs_f64();
            }
            self.publish();
            Ok(())
        }

        fn publish(&self) {
            let info = self.info.clone();
            DispatchQueue::main().exec_async(move || autoreleasepool(|_| unsafe { show(&info) }));
        }
    }

    thread_local! {
        /// Pochette déjà préparée (fil principal seulement) : pas rechargée à chaque mise à jour.
        static ARTWORK: RefCell<Option<(String, Retained<AnyObject>)>> = const { RefCell::new(None) };
    }

    unsafe fn class(name: &std::ffi::CStr) -> Option<&'static AnyClass> {
        AnyClass::get(name)
    }

    unsafe fn ns_string(s: &str) -> *mut AnyObject {
        let c = CString::new(s.replace('\0', "")).unwrap_or_default();
        let Some(cls) = (unsafe { class(c"NSString") }) else { return std::ptr::null_mut() };
        unsafe { msg_send![cls, stringWithUTF8String: c.as_ptr()] }
    }

    unsafe fn ns_number(v: f64) -> *mut AnyObject {
        let Some(cls) = (unsafe { class(c"NSNumber") }) else { return std::ptr::null_mut() };
        unsafe { msg_send![cls, numberWithDouble: v] }
    }

    /// Fil principal uniquement.
    unsafe fn show(info: &Info) {
        unsafe {
            let (Some(center_class), Some(dict_class)) = (class(c"MPNowPlayingInfoCenter"), class(c"NSMutableDictionary"))
            else {
                return;
            };
            let center: *mut AnyObject = msg_send![center_class, defaultCenter];
            if center.is_null() {
                return;
            }
            if !info.track {
                ARTWORK.with(|a| a.borrow_mut().take());
                let _: () = msg_send![&*center, setNowPlayingInfo: std::ptr::null_mut::<AnyObject>()];
                return;
            }
            // Session audio réactivée à chaque reprise : après une interruption (appel, Siri,
            // autre appli), iOS la laisse inactive et retire 555 de l'écran verrouillé.
            if info.playing {
                crate::ios_audio_session();
            }
            let dict: *mut AnyObject = msg_send![dict_class, dictionary];
            let set = |key: *mut AnyObject, value: *mut AnyObject| {
                if !value.is_null() && !key.is_null() {
                    let _: () = msg_send![&*dict, setObject: value, forKey: key];
                }
            };
            set(MPMediaItemPropertyTitle, ns_string(&info.title));
            set(MPMediaItemPropertyArtist, ns_string(&info.artist));
            if let Some(album) = &info.album {
                set(MPMediaItemPropertyAlbumTitle, ns_string(album));
            }
            if let Some(d) = info.duration {
                set(MPMediaItemPropertyPlaybackDuration, ns_number(d));
            }
            set(MPNowPlayingInfoPropertyElapsedPlaybackTime, ns_number(info.elapsed));
            set(MPNowPlayingInfoPropertyPlaybackRate, ns_number(if info.playing { 1.0 } else { 0.0 }));
            set(MPNowPlayingInfoPropertyDefaultPlaybackRate, ns_number(1.0));
            if let Some(cls) = class(c"NSNumber") {
                let kind: *mut AnyObject = msg_send![cls, numberWithUnsignedInteger: MEDIA_TYPE_AUDIO];
                set(MPNowPlayingInfoPropertyMediaType, kind);
            }
            if let Some(art) = info.cover.as_deref().and_then(|p| artwork(p)) {
                set(MPMediaItemPropertyArtwork, art);
            }
            let _: () = msg_send![&*center, setNowPlayingInfo: dict];
            // L'état explicite (lecture / pause), en plus de la vitesse : sans lui, iOS peut
            // garder 555 « en pause » et cacher ses boutons.
            let state_sel = objc2::sel!(setPlaybackState:);
            let can: Bool = msg_send![&*center, respondsToSelector: state_sel];
            if can.as_bool() {
                let state: usize = if info.playing { PLAYING } else { PAUSED };
                let _: () = msg_send![&*center, setPlaybackState: state];
            }
        }
    }

    /// Ce que le système fait de la session audio.
    enum SessionEvent {
        /// Appel, Siri, AirPods pris par un autre appareil… : le système a coupé le son.
        Interrupted,
        /// Fin de l'interruption ; `resume` : le système invite à reprendre la lecture.
        InterruptionEnded { resume: bool },
        /// Casque ou AirPods débranchés / retirés : on met en pause, comme les autres lecteurs.
        HeadphonesGone,
        /// Le service audio du système a redémarré : toute sortie ouverte est morte.
        ServicesReset,
    }

    #[link(name = "AVFAudio", kind = "framework")]
    unsafe extern "C" {
        static AVAudioSessionInterruptionNotification: *mut AnyObject;
        static AVAudioSessionRouteChangeNotification: *mut AnyObject;
        static AVAudioSessionMediaServicesWereResetNotification: *mut AnyObject;
        static AVAudioSessionInterruptionTypeKey: *mut AnyObject;
        static AVAudioSessionInterruptionOptionKey: *mut AnyObject;
        static AVAudioSessionRouteChangeReasonKey: *mut AnyObject;
        static AVAudioSessionRouteChangePreviousRouteKey: *mut AnyObject;
        static AVAudioSessionPortHeadphones: *mut AnyObject;
        static AVAudioSessionPortBluetoothA2DP: *mut AnyObject;
        static AVAudioSessionPortBluetoothLE: *mut AnyObject;
        static AVAudioSessionPortBluetoothHFP: *mut AnyObject;
    }
    const INTERRUPTION_BEGAN: usize = 1;
    const SHOULD_RESUME: usize = 1;
    const OLD_DEVICE_UNAVAILABLE: usize = 2;

    /// Suit les interruptions et changements de sortie, et garde le lecteur (et donc l'écran
    /// verrouillé) en accord avec ce que fait vraiment le son.
    ///
    /// Sans ça, après une interruption (souvent : AirPods qui passent sur le Mac ou l'iPad puis
    /// reviennent), la sortie son reste arrêtée alors que 555 se croit en lecture : la session
    /// audio est inactive et iOS retire 555 de l'écran verrouillé.
    pub(super) fn follow_session(controller: std::sync::Arc<yato_core::Controller>, gate: std::sync::Arc<super::Gate>) {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<SessionEvent>();
        unsafe { observe(tx) };
        tauri::async_runtime::spawn(async move {
            // Pause décidée par une interruption (et non par l'utilisateur) : la reprise
            // proposée par le système ne relance que celle-ci.
            let mut paused_by_system = false;
            while let Some(event) = rx.recv().await {
                let _turn = gate.turn.lock().await;
                let playing = controller.snapshot().status == yato_core::Status::Playing;
                match event {
                    SessionEvent::Interrupted => {
                        controller.output_interrupted();
                        if playing {
                            let _ = controller.toggle().await;
                            paused_by_system = true;
                        }
                    }
                    SessionEvent::InterruptionEnded { resume } => {
                        crate::ios_audio_session();
                        if resume && paused_by_system && !playing {
                            let _ = controller.toggle().await;
                        }
                        paused_by_system = false;
                    }
                    SessionEvent::HeadphonesGone => {
                        *gate.headphones_lost.lock() = Some(std::time::Instant::now());
                        if playing {
                            let _ = controller.toggle().await;
                        }
                        paused_by_system = false;
                    }
                    SessionEvent::ServicesReset => {
                        controller.output_interrupted();
                        crate::ios_audio_session();
                        if playing {
                            // Pause puis lecture : la sortie est rouverte au passage.
                            let _ = controller.toggle().await;
                            let _ = controller.toggle().await;
                        }
                    }
                }
            }
        });
    }

    unsafe fn number_in(notification: *mut AnyObject, key: *mut AnyObject) -> Option<usize> {
        unsafe {
            if notification.is_null() || key.is_null() {
                return None;
            }
            let info: *mut AnyObject = msg_send![&*notification, userInfo];
            if info.is_null() {
                return None;
            }
            let value: *mut AnyObject = msg_send![&*info, objectForKey: key];
            if value.is_null() {
                return None;
            }
            Some(msg_send![&*value, unsignedIntegerValue])
        }
    }

    unsafe fn object_in(notification: *mut AnyObject, key: *mut AnyObject) -> *mut AnyObject {
        unsafe {
            if notification.is_null() || key.is_null() {
                return std::ptr::null_mut();
            }
            let info: *mut AnyObject = msg_send![&*notification, userInfo];
            if info.is_null() {
                return std::ptr::null_mut();
            }
            msg_send![&*info, objectForKey: key]
        }
    }

    unsafe fn current_route() -> *mut AnyObject {
        unsafe {
            let Some(cls) = class(c"AVAudioSession") else { return std::ptr::null_mut() };
            let session: *mut AnyObject = msg_send![cls, sharedInstance];
            if session.is_null() {
                return std::ptr::null_mut();
            }
            msg_send![&*session, currentRoute]
        }
    }

    /// La sortie (AVAudioSessionRouteDescription) passe-t-elle par un casque ou des écouteurs
    /// (filaires, AirPods, Bluetooth) ?
    unsafe fn has_headphones(route: *mut AnyObject) -> bool {
        unsafe {
            if route.is_null() {
                return false;
            }
            let outputs: *mut AnyObject = msg_send![&*route, outputs];
            if outputs.is_null() {
                return false;
            }
            let count: usize = msg_send![&*outputs, count];
            let kinds = [
                AVAudioSessionPortHeadphones,
                AVAudioSessionPortBluetoothA2DP,
                AVAudioSessionPortBluetoothLE,
                AVAudioSessionPortBluetoothHFP,
            ];
            (0..count).any(|i| {
                let port: *mut AnyObject = msg_send![&*outputs, objectAtIndex: i];
                let kind: *mut AnyObject = if port.is_null() { std::ptr::null_mut() } else { msg_send![&*port, portType] };
                !kind.is_null()
                    && kinds.iter().any(|k| {
                        let same: Bool = msg_send![&*kind, isEqualToString: *k];
                        !k.is_null() && same.as_bool()
                    })
            })
        }
    }

    unsafe fn observe(tx: UnboundedSender<SessionEvent>) {
        unsafe {
            let Some(center_class) = class(c"NSNotificationCenter") else { return };
            let center: *mut AnyObject = msg_send![center_class, defaultCenter];
            if center.is_null() {
                return;
            }
            let listen = |name: *mut AnyObject, read: fn(*mut AnyObject) -> Option<SessionEvent>| {
                if name.is_null() {
                    return;
                }
                let tx = tx.clone();
                let block = RcBlock::new(move |n: *mut AnyObject| {
                    if let Some(event) = read(n) {
                        let _ = tx.send(event);
                    }
                });
                // Gardé par le centre de notifications pour toute la vie de l'appli.
                let _: *mut AnyObject = msg_send![
                    &*center,
                    addObserverForName: name,
                    object: std::ptr::null_mut::<AnyObject>(),
                    queue: std::ptr::null_mut::<AnyObject>(),
                    usingBlock: &*block
                ];
            };
            listen(AVAudioSessionInterruptionNotification, |n| {
                if number_in(n, AVAudioSessionInterruptionTypeKey)? == INTERRUPTION_BEGAN {
                    Some(SessionEvent::Interrupted)
                } else {
                    let options = number_in(n, AVAudioSessionInterruptionOptionKey).unwrap_or(0);
                    Some(SessionEvent::InterruptionEnded { resume: options & SHOULD_RESUME != 0 })
                }
            });
            listen(AVAudioSessionRouteChangeNotification, |n| {
                // La raison donnée par iOS ne suffit pas toujours (AirPods retirés des oreilles) :
                // on compare aussi la sortie d'avant et celle de maintenant.
                let reason_lost = number_in(n, AVAudioSessionRouteChangeReasonKey) == Some(OLD_DEVICE_UNAVAILABLE);
                let before = has_headphones(object_in(n, AVAudioSessionRouteChangePreviousRouteKey));
                let now = has_headphones(current_route());
                (reason_lost || (before && !now)).then_some(SessionEvent::HeadphonesGone)
            });
            listen(AVAudioSessionMediaServicesWereResetNotification, |_| Some(SessionEvent::ServicesReset));
        }
    }

    /// La pochette (fichier local) en MPMediaItemArtwork, gardée tant que le morceau ne change pas.
    unsafe fn artwork(path: &str) -> Option<*mut AnyObject> {
        ARTWORK.with(|cache| unsafe {
            let mut cache = cache.borrow_mut();
            if let Some((p, art)) = cache.as_ref()
                && p == path
            {
                return Some(Retained::as_ptr(art) as *mut AnyObject);
            }
            *cache = None;
            let data: *mut AnyObject = msg_send![class(c"NSData")?, dataWithContentsOfFile: ns_string(path)];
            if data.is_null() {
                return None;
            }
            let image: *mut AnyObject = msg_send![class(c"UIImage")?, imageWithData: data];
            let image = Retained::retain(image)?;
            let size: CGSize = msg_send![&*image, size];
            if size.width <= 0.0 || size.height <= 0.0 {
                return None;
            }
            let handler = RcBlock::new(move |_wanted: CGSize| -> *mut AnyObject { Retained::as_ptr(&image) as *mut AnyObject });
            let art: *mut AnyObject = msg_send![class(c"MPMediaItemArtwork")?, alloc];
            let art: *mut AnyObject = msg_send![art, initWithBoundsSize: size, requestHandler: &*handler];
            let art = Retained::from_raw(art)?;
            let ptr = Retained::as_ptr(&art) as *mut AnyObject;
            *cache = Some((path.to_owned(), art));
            Some(ptr)
        })
    }

    /// Boutons de l'écran verrouillé, des écouteurs et de la voiture → `events`.
    unsafe fn register_commands(events: UnboundedSender<MediaControlEvent>) {
        unsafe {
            // L'appli reçoit les commandes à distance (écouteurs, voiture en Bluetooth).
            if let Some(app_class) = class(c"UIApplication") {
                let app: *mut AnyObject = msg_send![app_class, sharedApplication];
                if !app.is_null() {
                    let _: () = msg_send![&*app, beginReceivingRemoteControlEvents];
                }
            }
            let Some(center_class) = class(c"MPRemoteCommandCenter") else { return };
            let center: *mut AnyObject = msg_send![center_class, sharedCommandCenter];
            if center.is_null() {
                return;
            }
            let on = |command: *mut AnyObject, event: fn(*mut AnyObject) -> Option<MediaControlEvent>| {
                if command.is_null() {
                    return;
                }
                let events = events.clone();
                let handler = RcBlock::new(move |e: *mut AnyObject| -> isize {
                    match event(e).map(|ev| events.send(ev)) {
                        Some(Ok(())) => HANDLED,
                        _ => NOTHING_PLAYING,
                    }
                });
                let _: () = msg_send![&*command, setEnabled: Bool::YES];
                let _: *mut AnyObject = msg_send![&*command, addTargetWithHandler: &*handler];
            };
            on(msg_send![&*center, togglePlayPauseCommand], |_| Some(MediaControlEvent::Toggle));
            on(msg_send![&*center, playCommand], |_| Some(MediaControlEvent::Play));
            on(msg_send![&*center, pauseCommand], |_| Some(MediaControlEvent::Pause));
            on(msg_send![&*center, nextTrackCommand], |_| Some(MediaControlEvent::Next));
            on(msg_send![&*center, previousTrackCommand], |_| Some(MediaControlEvent::Previous));
            on(msg_send![&*center, changePlaybackPositionCommand], |e| {
                if e.is_null() {
                    return None;
                }
                let at: f64 = msg_send![&*e, positionTime];
                Some(MediaControlEvent::SetPosition(MediaPosition(std::time::Duration::from_secs_f64(at.max(0.0)))))
            });
            // Sans ça, iOS (et les autoradios) peuvent montrer « ±15 s » au lieu de précédent /
            // suivant.
            let off: [*mut AnyObject; 4] = [
                msg_send![&*center, skipForwardCommand],
                msg_send![&*center, skipBackwardCommand],
                msg_send![&*center, seekForwardCommand],
                msg_send![&*center, seekBackwardCommand],
            ];
            for command in off {
                if !command.is_null() {
                    let _: () = msg_send![&*command, setEnabled: Bool::NO];
                }
            }
        }
    }
}
