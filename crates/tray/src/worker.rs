//! The device thread: owns the dongle, polls it, applies changes, follows plugging.

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

use log::{debug, info, warn};

use audezectl_core::hid::{self, Transport};
use audezectl_core::status::Status;
use audezectl_core::{Error, Maxwell};

use crate::app::{Connection, Request, Snapshot};
use crate::notify::{BatteryWatch, Notifier, Urgency};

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
    pub interval: Duration,
    /// How often to look again while there is no dongle or the headset is off.
    pub retry: Duration,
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
            interval: Duration::from_secs(30),
            retry: Duration::from_secs(4),
        }
    }

    pub fn run(mut self) {
        loop {
            if self.device.is_none() {
                self.connect();
            }
            let wait = match self.shown {
                Connection::Connected(_) => self.interval,
                _ => self.retry,
            };
            match self.rx.recv_timeout(wait) {
                Ok(Request::Quit) | Err(RecvTimeoutError::Disconnected) => return,
                Ok(Request::Set(value)) => {
                    self.apply(value);
                    self.refresh();
                }
                Ok(Request::Refresh) | Err(RecvTimeoutError::Timeout) => {
                    // Several clicks while busy need only one refresh.
                    while matches!(self.rx.try_recv(), Ok(Request::Refresh)) {}
                    self.refresh();
                }
            }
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
                self.refresh();
            }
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
        let connection = match e {
            Error::DongleUnresponsive => Connection::DongleUnresponsive,
            _ => Connection::NoDongle { reason: None },
        };
        self.show(connection);
    }

    fn refresh(&mut self) {
        let Some(m) = self.device.as_mut() else { return };
        let generation = m.generation;
        match m.status() {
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
        assert_eq!(published, 1, "only the first snapshot is new");
    }
}
