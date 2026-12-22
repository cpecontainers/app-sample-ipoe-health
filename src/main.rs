//! IPoE session health checks from the gateway, as
//! draft-patterson-intarea-ipoe-health-05 describes them: a probe the
//! upstream router reflects, the draft's timers and startup rules, and,
//! when asked, a DHCP renew through the gateway's data model once the
//! session is found dead. PPPoE has LCP echo for this; IPoE has nothing,
//! and a gateway can sit on a stale lease until it expires.
//!
//! The parameters are set statically, which the draft allows (3.1), and
//! not from its DHCP option, so nothing in the gateway's DHCP client
//! changes. State and events are published as a USP Service.

mod health;
mod probe;
mod wan;

use health::{Event, Health, Params};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use usp::service::{Model, Param, Schema};

const fn param(name: &'static str, ty: u8, writable: bool) -> Param {
    Param { name, ty, writable }
}

static SCHEMA: Schema = Schema {
    endpoint: "os::ipoe-health",
    root: "Device.X_CPECONTAINERS-IO_IPoEHealth.",
    data_model_uri: "urn:cpecontainers-io:ipoe-health-1-0-0",
    params: &[
        param("Interval", usp::UNSIGNED_INT, true),
        param("RetryInterval", usp::UNSIGNED_INT, true),
        param("Limit", usp::UNSIGNED_INT, true),
        param("Renew", usp::BOOLEAN, true),
        param("Status", usp::STRING, false),
        param("Interface", usp::STRING, false),
        param("IPAddress", usp::STRING, false),
        param("Router", usp::STRING, false),
        param("ConsecutiveFailures", usp::UNSIGNED_INT, false),
        param("ProbesSent", usp::UNSIGNED_INT, false),
        param("ProbesReturned", usp::UNSIGNED_INT, false),
        param("LastRoundTrip", usp::UNSIGNED_INT, false),
        param("Failures", usp::UNSIGNED_INT, false),
        param("Renews", usp::UNSIGNED_INT, false),
    ],
    events: &[
        ("Failed!", &["IPAddress", "ConsecutiveFailures"]),
        ("Recovered!", &["IPAddress", "DownSeconds"]),
        ("Unusable!", &["IPAddress"]),
    ],
    tables: &[],
};

struct State {
    params: Params,
    renew: bool,
    health: Health,
    wan: Option<wan::Wan>,
    sent: u64,
    returned: u64,
    last_rtt_us: Option<u64>,
    failures: u64,
    renews: u64,
}

fn range(name: &str, value: &str, lo: u64, hi: u64) -> Result<u64, (String, String)> {
    value
        .parse()
        .ok()
        .filter(|v| (lo..=hi).contains(v))
        .ok_or_else(|| (name.to_string(), format!("{name} is {lo} to {hi}")))
}

impl Model for State {
    fn values(&self) -> Vec<(&'static str, String)> {
        let mut v = vec![
            ("Interval", self.params.interval.to_string()),
            ("RetryInterval", self.params.retry.to_string()),
            ("Limit", self.params.limit.to_string()),
            ("Renew", self.renew.to_string()),
            ("Status", self.health.status.name().to_string()),
            ("ConsecutiveFailures", self.health.failures.to_string()),
            ("ProbesSent", self.sent.to_string()),
            ("ProbesReturned", self.returned.to_string()),
            ("Failures", self.failures.to_string()),
            ("Renews", self.renews.to_string()),
        ];
        if let Some(w) = &self.wan {
            v.push(("Interface", w.interface.clone()));
            v.push(("IPAddress", w.address.to_string()));
            v.push(("Router", w.router.to_string()));
        }
        if let Some(rtt) = self.last_rtt_us {
            v.push(("LastRoundTrip", rtt.to_string()));
        }
        v
    }

    fn set(&mut self, settings: &[(String, String)]) -> Result<(), (String, String)> {
        let mut p = self.params;
        let mut renew = self.renew;
        for (name, value) in settings {
            match name.as_str() {
                "Interval" => p.interval = range(name, value, 1, 86400)?,
                "RetryInterval" => p.retry = range(name, value, 1, 3600)?,
                "Limit" => p.limit = range(name, value, 1, 255)? as u32,
                "Renew" => {
                    renew = match value.as_str() {
                        "true" | "1" => true,
                        "false" | "0" => false,
                        _ => return Err((name.clone(), "Renew is true or false".into())),
                    }
                }
                _ => return Err((name.clone(), "parameter is not writable".into())),
            }
        }
        self.params = p;
        self.renew = renew;
        // New settings start checking again, which is also the way out of
        // Unusable once the upstream router reflects.
        self.health.restart();
        Ok(())
    }
}

fn line(event: &str, w: &wan::Wan, extra: &str) -> String {
    format!(
        r#"{{"app":"ipoe-health","version":"{}","event":"{event}","address":"{}"{extra}}}"#,
        env!("CARGO_PKG_VERSION"),
        w.address
    )
}

/// Asks the gateway's DHCP client to renew the lease on `w`, through the
/// Broker. The client is the one holding the address, or the only one.
/// Returns what was done.
fn renew(socket: Option<&str>, w: &wan::Wan) -> Result<String, String> {
    let mut c =
        usp::client::Client::connect(socket, "os::ipoe-health-renew", Duration::from_secs(5))
            .map_err(|e| e.to_string())?;
    let found = c
        .get(&["Device.DHCPv4.Client.*.IPAddress"])
        .map_err(|e| e.to_string())?;
    let clients: Vec<(String, String)> = found.into_iter().flat_map(|f| f.params).collect();
    let addr = w.address.to_string();
    let object = clients
        .iter()
        .find(|(_, v)| *v == addr)
        .or(if clients.len() == 1 {
            clients.first()
        } else {
            None
        })
        .map(|(p, _)| p.trim_end_matches("IPAddress").to_string())
        .ok_or(format!("no DHCPv4 client holds {addr}"))?;
    // TR-181 2.12 made Renew a command. Before that, as on RDK-B 2026Q1,
    // it is a boolean parameter that renews when set to true.
    let command = format!("{object}Renew()");
    match c.operate(&command, &[]) {
        Ok(_) => Ok(command),
        Err(first) => c
            .set(&object, &[("Renew", "true")])
            .map(|_| format!("{object}Renew=true"))
            .map_err(|e| format!("{command}: {first}; {object}Renew=true: {e}")),
    }
}

/// Sends a USP event with its arguments.
type Emit<'a> = dyn Fn(&str, &[(&str, String)]) + 'a;

/// Acts on what one probe changed: a line on stdout, a USP event, and a
/// renew when the session is found dead and renewing is on.
fn announce(
    event: Event,
    w: &wan::Wan,
    state: &Mutex<State>,
    event_out: &Emit<'_>,
    client_socket: Option<&str>,
) {
    let addr = w.address.to_string();
    match event {
        Event::Up => println!("{}", line("up", w, "")),
        Event::Unusable => {
            println!("{}", line("unusable", w, ""));
            event_out("Unusable!", &[("IPAddress", addr)]);
        }
        Event::Failed => {
            let (failures, renew_on) = {
                let s = state.lock().unwrap();
                (s.health.failures, s.renew)
            };
            println!(
                "{}",
                line("failed", w, &format!(r#","consecutive":{failures}"#))
            );
            event_out(
                "Failed!",
                &[
                    ("IPAddress", addr),
                    ("ConsecutiveFailures", failures.to_string()),
                ],
            );
            if renew_on {
                match renew(client_socket, w) {
                    Ok(cmd) => {
                        state.lock().unwrap().renews += 1;
                        println!("{}", line("renew", w, &format!(r#","command":"{cmd}""#)));
                    }
                    Err(e) => eprintln!("ipoe-health: renew: {e}"),
                }
            }
        }
        Event::Recovered { down_for } => {
            let secs = down_for.as_secs();
            println!(
                "{}",
                line("recovered", w, &format!(r#","down_seconds":{secs}"#))
            );
            event_out(
                "Recovered!",
                &[("IPAddress", addr), ("DownSeconds", secs.to_string())],
            );
        }
    }
}

fn main() {
    // The app is its container's first process, which gets no stop
    // signal unless it asks: without this a stop waits for the kill.
    usp::stop::exit_on_signal();
    let env = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    let number = |name: &str, default: u64, lo: u64, hi: u64| match env(name) {
        None => default,
        Some(v) => range(name, &v, lo, hi).unwrap_or_else(|(_, msg)| {
            eprintln!("ipoe-health: {msg}");
            std::process::exit(2);
        }),
    };
    let d = Params::default();
    let params = Params {
        interval: number("IPOE_HEALTH_INTERVAL_SECONDS", d.interval, 1, 86400),
        retry: number("IPOE_HEALTH_RETRY_SECONDS", d.retry, 1, 3600),
        limit: number("IPOE_HEALTH_LIMIT", u64::from(d.limit), 1, 255) as u32,
    };
    let timeout = Duration::from_millis(number("IPOE_HEALTH_TIMEOUT_MS", 1000, 10, 10000));
    let port = number("IPOE_HEALTH_PORT", u64::from(probe::PORT), 1, 65535) as u16;
    let only = env("IPOE_HEALTH_INTERFACE");
    let client_socket = env("IPOE_HEALTH_CLIENT_SOCKET");

    let state = Arc::new(Mutex::new(State {
        params,
        renew: matches!(env("IPOE_HEALTH_RENEW").as_deref(), Some("1" | "true")),
        health: Health::default(),
        wan: None,
        sent: 0,
        returned: 0,
        last_rtt_us: None,
        failures: 0,
        renews: 0,
    }));
    let service = usp::service::start(&SCHEMA, state.clone(), env("IPOE_HEALTH_SERVICE_SOCKET"));

    let epoch = Instant::now();
    let mut socket: Option<(u32, probe::Socket)> = None;
    let mut seq: u32 = 0;
    let mut said = String::new();
    loop {
        let started = Instant::now();
        let (p, stopped) = {
            let s = state.lock().unwrap();
            (s.params, s.health.wait(&s.params).is_none())
        };
        // No lease, no check: until the gateway's DHCP client binds one
        // there is nothing to check, and that is not counted as a loss.
        let w = if stopped {
            None
        } else {
            match wan::find(only.as_deref()) {
                Ok(w) => {
                    said.clear();
                    Some(w)
                }
                Err(e) => {
                    if e != said {
                        eprintln!("ipoe-health: {e}");
                        said = e;
                    }
                    None
                }
            }
        };
        if let Some(w) = w {
            if socket.as_ref().map(|(i, _)| *i) != Some(w.index) {
                socket = probe::Socket::open(w.index, port)
                    .map(|s| (w.index, s))
                    .map_err(|e| eprintln!("ipoe-health: packet socket on {}: {e}", w.interface))
                    .ok();
            }
            if let Some((_, sock)) = &socket {
                seq = seq.wrapping_add(1);
                let packet = probe::build(w.address, w.address, port, seq, probe::now_ns(epoch));
                let sent_at = Instant::now();
                let returned = sock
                    .send(&w.router_mac, &packet)
                    .and_then(|_| sock.await_return(w.address, port, seq, sent_at + timeout))
                    .unwrap_or_else(|e| {
                        eprintln!("ipoe-health: probe: {e}");
                        false
                    });
                let rtt = sent_at.elapsed();
                let event = {
                    let mut s = state.lock().unwrap();
                    s.sent += 1;
                    if returned {
                        s.returned += 1;
                        s.last_rtt_us = Some(rtt.as_micros() as u64);
                    }
                    s.wan = Some(w.clone());
                    let ev = s.health.record(returned, &p, Instant::now());
                    if ev == Some(Event::Failed) {
                        s.failures += 1;
                    }
                    ev
                };
                if let Some(ev) = event {
                    announce(
                        ev,
                        &w,
                        &state,
                        &|name, args| service.event(name, args),
                        client_socket.as_deref(),
                    );
                }
            }
        }
        // Slept a second at a time, so new settings take effect promptly.
        // Once checking has stopped, only a Set wakes it.
        loop {
            std::thread::sleep(Duration::from_secs(1));
            let s = state.lock().unwrap();
            if let Some(wait) = s.health.wait(&s.params) {
                if started.elapsed().as_secs() >= wait {
                    break;
                }
            }
        }
    }
}
