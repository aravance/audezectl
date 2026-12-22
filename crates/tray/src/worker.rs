//! The device thread: owns the dongle, polls it, applies changes, follows plugging.

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use log::{debug, info, warn};

use audezectl_core::hid::{self, Transport};
use audezectl_core::settings::Setting;
use audezectl_core::status::Status;
use audezectl_core::{Error, Maxwell};

use crate::app::{Connection, Request, Snapshot};
use crate::notify::{BatteryWatch, Notifier, Urgency};

/// Settings with a physical control on the headset. It does not announce changes to them, so
/// they are read in turn, one per tick: a read takes about 120 ms over the air.
const CONTROLS: [Setting; 3] = [Setting::MicMute, Setting::ChatMix, Setting::NoiseFilter];

/// Where state changes go: the tray in the app, a recorder in tests.
pub trait Sink {
    fn publish(&mut self, connection: Connection);
    fn notify(&mut self, summary: &str, body: &str, urgency: Urgency);
}

/// Opens the first control interface found; `Ok(None)` when there is none.
pub type Opener<T> = Box<dyn FnMut() -> Result<Option<Maxwell<T>>, Error> + Send>;

pub fn open_first() -> Result<Option<Maxwell<hid::Hidraw>>, Error> {
    match hid::enumerate()?.first() {
        Some(info) => {
            info!("using {} ({})", info.path.display(), info.name);
            Maxwell::open(info).map(Some)
        }
        None => Ok(None),
    }
}

pub struct Worker<T: Transport, S: Sink> {
    rx: Receiver<Request>,
    sink: S,
    open: Opener<T>,
    device: Option<Maxwell<T>>,
    shown: Connection,
    battery: BatteryWatch,
    /// When everything was last read, or at least tried.
    last_refresh: Instant,
    /// When the dongle went away, if it may only be resetting.
    lost_at: Option<Instant>,
    next_control: usize,
    /// How often to read everything while the headset is connected.
    pub interval: Duration,
    /// How often to look again while there is no dongle or the headset is off.
    pub retry: Duration,
    /// Pause between ticks: each checks for link events and reads one of [`CONTROLS`].
    pub tick: Duration,
    /// How long a vanished dongle may stay away before it is reported as unplugged. It resets
    /// itself, and is gone for about 2 s, whenever the headset switches on or off.
    pub grace: Duration,
}

impl<T: Transport, S: Sink> Worker<T, S> {
    pub fn new(rx: Receiver<Request>, sink: S, open: Opener<T>, low_battery: u8) -> Self {
        Worker {
            rx,
            sink,
            open,
            device: None,
            shown: Connection::Starting,
            battery: BatteryWatch::new(low_battery),
            last_refresh: Instant::now(),
            lost_at: None,
            next_control: 0,
            interval: Duration::from_secs(30),
            retry: Duration::from_secs(4),
            tick: Duration::from_millis(250),
            grace: Duration::from_secs(5),
        }
    }

    pub fn run(mut self) {
        loop {
            if self.device.is_none() {
                self.connect();
            }
            let wait = if self.device.is_some() || self.resetting() { self.tick } else { self.retry };
            match self.rx.recv_timeout(wait) {
                Ok(Request::Quit) | Err(RecvTimeoutError::Disconnected) => return,
                Ok(Request::Set(value)) => {
                    self.apply(value);
                    self.refresh();
                }
                Err(RecvTimeoutError::Timeout) => self.on_tick(),
                Ok(Request::Refresh) => {
                    // Several clicks while busy need only one refresh.
                    while matches!(self.rx.try_recv(), Ok(Request::Refresh)) {}
                    self.refresh();
                }
            }
        }
    }

    fn resetting(&self) -> bool {
        self.lost_at.is_some_and(|t| t.elapsed() < self.grace)
    }

    fn on_tick(&mut self) {
        let Some(m) = self.device.as_mut() else { return };
        let connected = matches!(self.shown, Connection::Connected(_));
        match m.link_change() {
            Ok(Some(true)) => {
                self.show_reading();
                return self.refresh();
            }
            Ok(Some(false)) => {
                self.last_refresh = Instant::now();
                return self.show(Connection::HeadsetOff);
            }
            Ok(None) => {}
            Err(e) if e.is_fatal() => return self.lost(&e),
            Err(e) => return debug!("cannot check for events: {e}"),
        }
        if self.last_refresh.elapsed() >= if connected { self.interval } else { self.retry } {
            self.refresh();
        } else if connected {
            self.read_control();
        }
    }

    /// Reads the next of [`CONTROLS`] and shows it if it changed.
    fn read_control(&mut self) {
        let (Some(m), Connection::Connected(snapshot)) = (self.device.as_mut(), &self.shown) else { return };
        let setting = CONTROLS[self.next_control];
        self.next_control = (self.next_control + 1) % CONTROLS.len();
        match m.get(setting) {
            Ok(value) => {
                let mut snapshot = snapshot.clone();
                snapshot.values.insert(setting, value);
                self.show(Connection::Connected(snapshot));
            }
            // Probably switched off or out of range: a full read finds out.
            Err(e) if e.is_timeout() => self.refresh(),
            Err(e) if e.is_fatal() => self.lost(&e),
            Err(e) => debug!("reading {setting} failed: {e}"),
        }
    }

    fn show(&mut self, connection: Connection) {
        if connection != self.shown {
            debug!("now {connection:?}");
            self.shown = connection.clone();
            self.sink.publish(connection);
        }
    }

    fn connect(&mut self) {
        match (self.open)() {
            Ok(Some(m)) => {
                self.device = Some(m);
                self.lost_at = None;
                self.refresh();
            }
            // Keep showing the last state; the udev permissions can lag the node, too.
            Ok(None) | Err(_) if self.resetting() => {}
            Ok(None) => self.show(Connection::NoDongle { reason: None }),
            Err(e) => {
                warn!("cannot open the dongle: {e}");
                self.show(Connection::NoDongle { reason: Some(e.to_string()) });
            }
        }
    }

    fn lost(&mut self, e: &Error) {
        info!("lost the device: {e}");
        self.device = None;
        match e {
            Error::DongleUnresponsive => self.show(Connection::DongleUnresponsive),
            // `connect` reports it as unplugged if it is not back in time.
            _ => self.lost_at = Some(Instant::now()),
        }
    }

    /// Shows that the headset is on, unless its settings are already on display.
    fn show_reading(&mut self) {
        if !matches!(self.shown, Connection::Connected(_)) {
            self.show(Connection::Reading);
        }
    }

    fn refresh(&mut self) {
        // Taken out so the state can be shown while the device is being read.
        let Some(mut m) = self.device.take() else { return };
        self.last_refresh = Instant::now();
        let generation = m.generation;
        let status = m.status_with(|| self.show_reading());
        self.device = Some(m);
        match status {
            Ok(Status { headset: None, .. }) => self.show(Connection::HeadsetOff),
            Ok(Status { headset: Some(h), .. }) => {
                let battery = h.battery.as_ref().ok().copied();
                if let Some((message, urgency)) = battery.and_then(|b| self.battery.update(b)) {
                    self.sink.notify(&message, "Charge the Maxwell soon.", urgency);
                }
                let values: HashMap<_, _> = h.settings.into_iter().filter_map(|(s, v)| Some((s, v.ok()?))).collect();
                self.show(Connection::Connected(Snapshot { generation, firmware: h.firmware, battery, values }));
            }
            // Another program (the CLI) is using the dongle: try again on the next round.
            Err(Error::Busy) => debug!("device busy, skipping this refresh"),
            Err(e) if e.is_fatal() => self.lost(&e),
            Err(e) => warn!("refresh failed: {e}"),
        }
    }

    fn apply(&mut self, value: audezectl_core::settings::Value) {
        let Some(m) = self.device.as_mut() else { return };
        let setting = value.setting();
        if let Err(e) = m.set(value) {
            warn!("setting {setting} to {value} failed: {e}");
            self.sink.notify(&format!("Could not change {setting}"), &e.to_string(), Urgency::Normal);
            if e.is_fatal() {
                self.lost(&e);
            }
        }
    }
}

/// The real sink: updates the tray item and shows desktop notifications.
pub struct TraySink {
    pub handle: ksni::blocking::Handle<crate::app::TrayApp>,
    pub notifier: Notifier,
}

impl Sink for TraySink {
    fn publish(&mut self, connection: Connection) {
        self.handle.update(|t| t.connection = connection);
    }

    fn notify(&mut self, summary: &str, body: &str, urgency: Urgency) {
        self.notifier.send(summary, body, urgency);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use audezectl_core::settings::{Setting, Value};
    use audezectl_core::testing::{Sim, SimTransport, simulated};
    use std::sync::mpsc::{self, Sender};
    use std::sync::{Arc, Mutex};
    use std::thread;

    #[derive(Default, Clone)]
    struct Recorder(Arc<Mutex<(Vec<Connection>, Vec<String>)>>);

    impl Sink for Recorder {
        fn publish(&mut self, c: Connection) {
            self.0.lock().unwrap().0.push(c);
        }
        fn notify(&mut self, summary: &str, _body: &str, _u: Urgency) {
            self.0.lock().unwrap().1.push(summary.to_string());
        }
    }

    /// A worker on a simulated dongle that can be "plugged" in and out.
    fn start(plugged: Arc<Mutex<bool>>) -> (Arc<Mutex<Sim>>, Sender<Request>, Recorder, thread::JoinHandle<()>) {
        start_with(plugged, |_| {})
    }

    fn start_with(
        plugged: Arc<Mutex<bool>>,
        tune: impl FnOnce(&mut Worker<SimTransport, Recorder>),
    ) -> (Arc<Mutex<Sim>>, Sender<Request>, Recorder, thread::JoinHandle<()>) {
        let (sim, _) = simulated();
        let (tx, rx) = mpsc::channel();
        let rec = Recorder::default();
        let s = sim.clone();
        let open: Opener<SimTransport> = Box::new(move || {
            if !*plugged.lock().unwrap() {
                return Ok(None);
            }
            s.lock().unwrap().unplugged = false;
            let mut m = Maxwell::new(SimTransport(s.clone()), hid::Link::Dongle);
            m.generation = Some(hid::Generation::Maxwell);
            m.poll_interval = Duration::from_millis(1);
            m.timeout = Duration::from_millis(20);
            m.report_gap = Duration::ZERO;
            Ok(Some(m))
        });
        let mut w = Worker::new(rx, rec.clone(), open, 15);
        w.interval = Duration::from_millis(30);
        w.retry = Duration::from_millis(10);
        w.tick = Duration::from_millis(2);
        w.grace = Duration::from_millis(100);
        tune(&mut w);
        (sim, tx, rec, thread::spawn(move || w.run()))
    }

    fn wait_for(rec: &Recorder, what: impl Fn(&Connection) -> bool) -> Connection {
        for _ in 0..400 {
            if let Some(c) = rec.0.lock().unwrap().0.last()
                && what(c)
            {
                return c.clone();
            }
            thread::sleep(Duration::from_millis(5));
        }
        panic!("never reached the expected state; saw {:?}", rec.0.lock().unwrap().0);
    }

    #[test]
    fn follows_the_headset_and_applies_changes() {
        let plugged = Arc::new(Mutex::new(true));
        let (sim, tx, rec, worker) = start(plugged.clone());
        let c = wait_for(&rec, |c| matches!(c, Connection::Connected(_)));
        let Connection::Connected(s) = c else { unreachable!() };
        assert_eq!(s.battery, Some(89));
        assert_eq!(s.values[&Setting::ChatMix], Value::ChatMix(10));

        tx.send(Request::Set(Value::ChatMix(16))).unwrap();
        wait_for(&rec, |c| matches!(c, Connection::Connected(s) if s.values[&Setting::ChatMix] == Value::ChatMix(16)));
        assert_eq!(sim.lock().unwrap().configs[&0x0B], [16]);

        sim.lock().unwrap().headset_on = false;
        wait_for(&rec, |c| *c == Connection::HeadsetOff);
        sim.lock().unwrap().headset_on = true;
        wait_for(&rec, |c| matches!(c, Connection::Connected(_)));

        // Unplug: the device errors out, the worker lets go and keeps looking.
        *plugged.lock().unwrap() = false;
        sim.lock().unwrap().unplugged = true;
        wait_for(&rec, |c| *c == Connection::NoDongle { reason: None });
        *plugged.lock().unwrap() = true;
        wait_for(&rec, |c| matches!(c, Connection::Connected(_)));

        tx.send(Request::Quit).unwrap();
        worker.join().unwrap();
    }

    /// Full reads are an hour apart here, so only events and control reads can notice anything.
    #[test]
    fn events_and_controls_do_not_wait_for_a_full_read() {
        let plugged = Arc::new(Mutex::new(true));
        let (sim, tx, rec, worker) = start_with(plugged.clone(), |w| {
            w.interval = Duration::from_secs(3600);
            w.retry = Duration::from_secs(3600);
            w.grace = Duration::from_secs(3600);
        });
        wait_for(&rec, |c| matches!(c, Connection::Connected(_)));

        sim.lock().unwrap().enums.insert(0x22, 0x00);
        let muted = Value::MicMuted(true);
        wait_for(&rec, |c| matches!(c, Connection::Connected(s) if s.values[&Setting::MicMute] == muted));

        sim.lock().unwrap().switch_headset(false);
        wait_for(&rec, |c| *c == Connection::HeadsetOff);
        sim.lock().unwrap().switch_headset(true);
        wait_for(&rec, |c| matches!(c, Connection::Connected(_)));
        let seen = rec.0.lock().unwrap().0.clone();
        assert!(
            matches!(seen[..], [.., Connection::HeadsetOff, Connection::Reading, Connection::Connected(_)]),
            "{seen:?}"
        );

        // The dongle resets when the headset switches; that must not show as unplugged.
        *plugged.lock().unwrap() = false;
        sim.lock().unwrap().unplugged = true;
        thread::sleep(Duration::from_millis(50));
        sim.lock().unwrap().configs.insert(0x0B, vec![4]);
        *plugged.lock().unwrap() = true;
        wait_for(&rec, |c| matches!(c, Connection::Connected(s) if s.values[&Setting::ChatMix] == Value::ChatMix(4)));
        assert!(!rec.0.lock().unwrap().0.iter().any(|c| matches!(c, Connection::NoDongle { .. })));

        tx.send(Request::Quit).unwrap();
        worker.join().unwrap();
    }

    #[test]
    fn failed_changes_are_notified_and_low_battery_warned() {
        let plugged = Arc::new(Mutex::new(true));
        let (sim, tx, rec, worker) = start(plugged);
        sim.lock().unwrap().battery = 12;
        wait_for(&rec, |c| matches!(c, Connection::Connected(_)));
        sim.lock().unwrap().ignore_writes = true;
        tx.send(Request::Set(Value::ChatMix(3))).unwrap();
        tx.send(Request::Quit).unwrap();
        worker.join().unwrap();
        let notes = rec.0.lock().unwrap().1.clone();
        assert!(notes.iter().any(|n| n == "Headset battery low: 12%"), "{notes:?}");
        assert!(notes.iter().any(|n| n == "Could not change chat-mix"), "{notes:?}");
    }

    #[test]
    fn identical_snapshots_are_not_republished() {
        let plugged = Arc::new(Mutex::new(true));
        let (_sim, tx, rec, worker) = start(plugged);
        wait_for(&rec, |c| matches!(c, Connection::Connected(_)));
        thread::sleep(Duration::from_millis(150)); // several polling rounds
        tx.send(Request::Quit).unwrap();
        worker.join().unwrap();
        let published = rec.0.lock().unwrap().0.len();
        assert_eq!(published, 2, "only \"reading\" and the first snapshot are new");
    }
}
