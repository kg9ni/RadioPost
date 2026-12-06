// SPDX-License-Identifier: MIT OR Apache-2.0
//! Aether as a **lease companion** while Mercury or Data2G (or any non-Aether modem) carries the
//! session on the same radio.
//!
//! Those TNCs have no `radio.hold`. Aether does (ADR-0147): this module opens Aether only to park
//! a scanning host (linbpq / RadioPost Gateway), tune the dial, and release when the session modem
//! is done. The ARQ session still goes through the modem in **Modem**.
//!
//! * **When.** The session **Modem** is a TNC URL (`mercury://…`, `data2g://…`, …), and
//!   [`aether_url`] is set (default `ws://127.0.0.1:8515`; on KG9NI use
//!   `RADIOPOST_LEASE_AETHER=ws://127.0.0.1:8915`; `off` disables). Not used when Modem is
//!   already Aether (`ws://…` or the lease adapter `127.0.0.1:8615`).
//! * **Park.** `tune` (or `listen` on when there is no dial) takes the lease; **Listen for P2P**
//!   keeps `listen` on so the dial stays until switched off.
//! * **Release.** Listen off, or closing the companion connection (`host_left`), so a scanner may
//!   resume. After a call, [`radiopost_aether::bridge::hold_after_call_s`] seconds first.
//! * **Missing Aether.** Said once; the session modem continues without a park.

use std::thread;
use std::time::{Duration, Instant};

use rpmi::host::{Event, Host};
use rpmi::tcp::Connection;
use rpmi::wire::{Caps as ModemCaps, Message as Line};
use serde_json::Value;

use crate::session::{Options, Picked, Tuned, adapter_for, app_name, mhz};
use crate::store::Error;

/// Environment key: Aether's control API for the lease, or `off` to disable.
pub const ENV_AETHER: &str = "RADIOPOST_LEASE_AETHER";

/// Default Aether control URL on the same machine.
pub const DEFAULT_AETHER: &str = "ws://127.0.0.1:8515";

/// Aether's control URL for the lease companion: `RADIOPOST_LEASE_AETHER`, else
/// [`DEFAULT_AETHER`]. `off` or empty disables the companion.
#[must_use]
pub fn aether_url() -> Option<String> {
    match std::env::var(ENV_AETHER) {
        Ok(s) => {
            let s = s.trim();
            if s.is_empty() || s.eq_ignore_ascii_case("off") {
                None
            } else {
                Some(s.to_owned())
            }
        }
        Err(_) => Some(DEFAULT_AETHER.to_owned()),
    }
}

/// Whether a session on `adapter` should open Aether for the radio lease.
///
/// Only for TNC-style Modems that do not speak `radio.hold` themselves. Aether as Modem
/// (`ws://…`) and the lease RPMI adapter (`host:port` such as `127.0.0.1:8615`) already hold
/// the radio in that path — opening a second companion would spam the log and hit the wrong
/// port on stations where Aether is not on 8515.
#[must_use]
pub fn needed(adapter: &str) -> bool {
    if aether_url().is_none() {
        return false;
    }
    let a = adapter.trim();
    if a.is_empty() || a.starts_with("ws://") || a.starts_with("wss://") {
        return false;
    }
    let lower = a.to_ascii_lowercase();
    if lower.starts_with("mercury://")
        || lower.starts_with("data2g://")
        || lower.starts_with("vara://")
        || lower.starts_with("ardop://")
        || lower.starts_with("packet://")
    {
        return true;
    }
    // Old separate adapter programs on a bare host:port (not the Aether lease adapter).
    // Opt in only — bare `127.0.0.1:8615` must not open a companion.
    std::env::var_os("RADIOPOST_LEASE_BARE").is_some()
}

/// An open Aether connection used only to hold and release the radio lease.
pub struct Companion {
    conn: Connection,
    host: Host,
    caps: ModemCaps,
    /// `listen` is on so the lease stays (Listen for P2P).
    keep_listen: bool,
}

impl Companion {
    /// Opens Aether for a non-Aether session modem. `None` when not needed or Aether is away
    /// (caller continues without a lease).
    pub fn open(session_adapter: &str, say: &mut dyn FnMut(&str)) -> Option<Companion> {
        if !needed(session_adapter) {
            return None;
        }
        let Some(url) = aether_url() else {
            return None;
        };
        match open_aether(&url) {
            Ok(c) => {
                tell(
                    say,
                    &format!(
                        "Aether lease companion at {url}: parks a scanning host while this modem \
                         is in use"
                    ),
                );
                Some(c)
            }
            Err(why) => {
                tell(
                    say,
                    &format!(
                        "no Aether lease companion ({why}): a scanning host may move the dial \
                         while {session_adapter} is in use"
                    ),
                );
                None
            }
        }
    }

    /// Parks a scanning host: tunes to `dial_hz` when given (retakes `radio.hold`), and with
    /// `keep` turns `listen` on so the lease stays until [`Companion::release`].
    ///
    /// `callsigns` are claimed on Aether before that keep-`listen` (Aether refuses `listen`
    /// with “no callsigns yet” otherwise). Outbound parks that only tune may pass `&[]`.
    pub fn park(
        &mut self,
        dial_hz: Option<u64>,
        keep: bool,
        callsigns: &[String],
        say: &mut dyn FnMut(&str),
    ) -> Result<(), Error> {
        let hz = dial_hz.or_else(|| self.dial_now());
        if let Some(hz) = hz.filter(|_| self.caps.dial) {
            let tune = self.host.tune(hz);
            self.ask(&tune).map_err(|why| {
                format!(
                    "Aether lease companion could not tune to {} MHz: {why}",
                    mhz(hz)
                )
            })?;
            tell(
                say,
                &format!("Aether lease: parked the radio on {} MHz", mhz(hz)),
            );
        } else if hz.is_none() && !keep {
            self.claim_then_listen(callsigns)?;
            self.keep_listen = true;
            tell(say, "Aether lease: parked a scanning host");
        } else if !self.caps.dial {
            if let Some(hz) = hz {
                tell(say, &by_hand(hz));
            }
        }
        if keep && !self.keep_listen {
            self.claim_then_listen(callsigns).map_err(|why| {
                format!("Aether lease companion could not keep the dial parked: {why}")
            })?;
            self.keep_listen = true;
        }
        Ok(())
    }

    /// Claim `callsigns` on Aether (when any), then `listen` on — required to hold the lease.
    fn claim_then_listen(&mut self, callsigns: &[String]) -> Result<(), Error> {
        if !callsigns.is_empty() {
            let refs: Vec<&str> = callsigns.iter().map(String::as_str).collect();
            let claim = self.host.callsigns(&refs);
            self.ask(&claim).map_err(|why| {
                format!("Aether lease companion could not claim callsigns: {why}")
            })?;
        }
        let listen = self.host.listen(true);
        self.ask(&listen)
            .map_err(|why| format!("the modem refused listen: {why}"))?;
        Ok(())
    }

    /// Whether Aether reports dials under scan (for tune-at-start).
    pub fn scanning(&mut self) -> Vec<u64> {
        let status = self.host.status();
        match self.ask(&status) {
            Ok(Event::Status { scanning, .. }) => scanning,
            _ => Vec::new(),
        }
    }

    /// Releases the lease now, or after [`radiopost_aether::bridge::hold_after_call_s`] when
    /// `after_call`.
    pub fn release(mut self, after_call: bool, say: &mut dyn FnMut(&str)) {
        if self.keep_listen {
            let listen = self.host.listen(false);
            if let Err(why) = self.ask(&listen) {
                tell(
                    say,
                    &format!("Aether lease companion could not release listen: {why}"),
                );
            }
            self.keep_listen = false;
        }
        if after_call {
            let s = radiopost_aether::bridge::hold_after_call_s();
            if s > 0 {
                tell(
                    say,
                    &format!("Aether lease: holding the radio {s} s after the call"),
                );
                thread::sleep(Duration::from_secs(s));
            }
        }
        self.conn.close();
        tell(say, "Aether lease: released; a scanning host may resume");
    }

    /// Tunes via Aether for a channel pick when the session modem has no dial.
    pub fn tune_picked(&mut self, dial_hz: u64, say: &mut dyn FnMut(&str)) -> Result<Picked, Error> {
        if !self.caps.dial {
            let picked = Picked {
                tuned: Tuned::ByHand,
                said: by_hand(dial_hz),
                tone: self.caps.tone,
            };
            tell(say, &picked.said);
            return Ok(picked);
        }
        let was = self.dial_now();
        let tune = self.host.tune(dial_hz);
        self.ask(&tune)
            .map_err(|why| format!("could not tune the radio to {} MHz: {why}", mhz(dial_hz)))?;
        let picked = if was == Some(dial_hz) {
            Picked {
                tuned: Tuned::There,
                said: format!("the radio is on {} MHz", mhz(dial_hz)),
                tone: self.caps.tone,
            }
        } else {
            Picked {
                tuned: Tuned::Moved(was.unwrap_or(dial_hz)),
                said: format!("tuned the radio to {} MHz", mhz(dial_hz)),
                tone: self.caps.tone,
            }
        };
        tell(say, &picked.said);
        Ok(picked)
    }

    /// Whether this companion can set the dial or key a tone.
    #[must_use]
    pub fn can_tune(&self) -> bool {
        self.caps.dial
    }

    /// Whether this companion keys a tuner tone.
    #[must_use]
    pub fn keys_tone(&self) -> bool {
        self.caps.tone
    }

    fn dial_now(&mut self) -> Option<u64> {
        let read = self.host.dial();
        match self.ask(&read) {
            Ok(Event::Dial { dial_hz, .. }) => Some(dial_hz),
            _ => None,
        }
    }

    fn ask(&mut self, m: &Line) -> Result<Event, Error> {
        self.conn
            .send(m)
            .map_err(|e| format!("Aether lease companion connection failed: {e}"))?;
        let want = m.get("id").cloned();
        let op = m
            .get("op")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            if Instant::now() > until {
                return Err(format!("Aether lease companion did not answer `{op}`"));
            }
            let e = self.next()?;
            match &e {
                Event::Ok { id } if Some(id) == want.as_ref() => return Ok(e),
                Event::Error { id, code, text } if id.as_ref() == want.as_ref() => {
                    return Err(format!(
                        "the modem refused {op}: {code}{}",
                        text.as_ref()
                            .map(|t| format!(" ({t})"))
                            .unwrap_or_default()
                    ));
                }
                Event::Dial { id, .. } if op == "dial" && id.as_ref() == want.as_ref() => {
                    return Ok(e);
                }
                Event::Status { id, .. } if op == "status" && id.as_ref() == want.as_ref() => {
                    return Ok(e);
                }
                _ => {}
            }
        }
    }

    fn next(&mut self) -> Result<Event, Error> {
        let m = self
            .conn
            .read_message()
            .map_err(|e| format!("Aether lease companion said nothing in time, or failed: {e}"))?
            .ok_or_else(|| "Aether lease companion closed the connection".to_owned())?;
        Event::read(&m)
            .map_err(|why| format!("Aether lease companion wrote what RP-4 does not: {why}"))
    }
}

fn open_aether(url: &str) -> Result<Companion, Error> {
    let opts = Options {
        app: format!("{} lease", app_name()),
        quiet: Duration::from_secs(15),
        ..Options::new(url)
    };
    let at = adapter_for(&opts.adapter)?;
    let patience = Instant::now() + Duration::from_secs(2);
    let (conn, host, caps) = loop {
        let mut conn = Connection::open(at.as_str()).map_err(|e| {
            format!(
                "cannot reach the Aether lease companion at {}: {e}",
                opts.adapter
            )
        })?;
        conn.set_timeout(Some(opts.quiet))
            .map_err(|e| e.to_string())?;
        let mut host = Host::new();
        let hello = host.hello(&opts.app);
        conn.send(&hello)
            .map_err(|e| format!("Aether lease companion connection failed: {e}"))?;
        match read_hello(&mut conn, &hello) {
            Ok(caps) => break (conn, host, caps),
            Err(why)
                if why.starts_with("the modem refused hello: busy") && Instant::now() < patience =>
            {
                thread::sleep(Duration::from_millis(100));
            }
            Err(why) => return Err(why),
        }
    };
    Ok(Companion {
        conn,
        host,
        caps,
        keep_listen: false,
    })
}

fn read_hello(conn: &mut Connection, hello: &Line) -> Result<ModemCaps, Error> {
    let want = hello.get("id").cloned();
    let until = Instant::now() + Duration::from_secs(15);
    loop {
        if Instant::now() > until {
            return Err("Aether lease companion did not answer hello".into());
        }
        let m = conn
            .read_message()
            .map_err(|e| format!("Aether lease companion said nothing in time, or failed: {e}"))?
            .ok_or_else(|| "Aether lease companion closed the connection".to_owned())?;
        let e = Event::read(&m)
            .map_err(|why| format!("Aether lease companion wrote what RP-4 does not: {why}"))?;
        match e {
            Event::Hello { id, caps, .. } if id.as_ref() == want.as_ref() => return Ok(caps),
            Event::Error { id, code, text, .. } if id.as_ref() == want.as_ref() => {
                return Err(format!(
                    "the modem refused hello: {code}{}",
                    text.map(|t| format!(" ({t})")).unwrap_or_default()
                ));
            }
            Event::Ok { id } if Some(&id) == want.as_ref() => {
                return Ok(ModemCaps::from_json(&Value::Null));
            }
            _ => {}
        }
    }
}

fn tell(say: &mut dyn FnMut(&str), line: &str) {
    say(line);
    radiopost::logfile::line(line);
}

fn by_hand(hz: u64) -> String {
    format!(
        "set the radio to {} MHz USB by hand: Aether cannot change the frequency",
        mhz(hz)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aether_session_needs_no_companion() {
        assert!(!needed("ws://127.0.0.1:8515"));
        assert!(!needed("  ws://127.0.0.1:8515 "));
        // lease RPMI adapter — already Aether's radio.hold path
        assert!(!needed("127.0.0.1:8615"));
    }

    #[test]
    fn tnc_adapter_is_eligible_for_companion() {
        // whether the companion opens depends on Aether being up; eligibility does not
        if aether_url().is_some() {
            assert!(needed("mercury://127.0.0.1:8300"));
            assert!(needed("data2g://127.0.0.1:9200"));
        }
        assert!(!needed("ws://127.0.0.1:8515"));
        assert!(!needed("127.0.0.1:8615"));
    }

    /// Live: park and release against a running Aether (`RADIOPOST_LEASE_AETHER`).
    #[test]
    #[ignore = "needs Aether: RADIOPOST_LEASE_AETHER=ws://127.0.0.1:8915"]
    fn companion_parks_and_releases_on_live_aether() {
        let mut said = Vec::new();
        let mut say = |line: &str| said.push(line.to_owned());
        let mut c = Companion::open("mercury://127.0.0.1:8300", &mut say)
            .expect("Aether lease companion should open when Aether is up");
        // tune-only park (outbound style)
        c.park(Some(7_101_300), false, &[], &mut say)
            .expect("park should take the radio lease");
        c.release(false, &mut say);
        assert!(
            said.iter().any(|l| l.contains("parked") || l.contains("lease")),
            "{said:?}"
        );
    }

    /// Live: keep-listen park needs callsigns claimed on Aether first.
    #[test]
    #[ignore = "needs Aether: RADIOPOST_LEASE_AETHER=ws://127.0.0.1:8915"]
    fn companion_keep_listen_with_callsigns_on_live_aether() {
        let mut said = Vec::new();
        let mut say = |line: &str| said.push(line.to_owned());
        let mut c = Companion::open("mercury://127.0.0.1:8300", &mut say)
            .expect("Aether lease companion should open when Aether is up");
        let signs = vec!["KG9NI".to_owned()];
        c.park(Some(7_101_000), true, &signs, &mut say)
            .expect("keep-listen park should claim callsigns then hold");
        thread::sleep(Duration::from_secs(8));
        c.release(false, &mut say);
        assert!(
            said.iter().any(|l| l.contains("parked the radio")),
            "{said:?}"
        );
        assert!(
            !said.iter().any(|l| l.contains("no callsigns yet")),
            "keep-listen must not hit no-callsigns: {said:?}"
        );
    }
}
