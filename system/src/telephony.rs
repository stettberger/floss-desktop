//! org.bluez.Telephony1 and org.bluez.Call1: the calls of a phone that is
//! connected through hands-free, as bluetoothd offers them since 5.81
//! (there `-E`, experimental; here always).
//!
//! The state comes from Floss' HF client socket (hf.rs). With Enhanced
//! Call Status (+CLCC, all current phones) the shim asks the phone for its
//! calls whenever an indicator changes and mirrors that list as
//! `<device>/telephony0/call<index>`; without it the calls are inferred
//! from the call, callsetup and callheld indicators.
//!
//! Call audio is not ours: floss-desktop-user routes the SCO link through
//! PipeWire.

use crate::address::{device_path, Address};
use crate::error::{BluezError, Result};
use crate::hf::{CurrentCall, HfEvent};
use crate::tree::Ctx;
use log::{debug, info};
use std::collections::BTreeMap;
use std::time::Duration;
use tokio::sync::oneshot;
use zbus::interface;
use zbus::zvariant::OwnedObjectPath;

pub const HFP_AG_UUID: &str = "0000111f-0000-1000-8000-00805f9b34fb";
const DIAL_TIMEOUT: Duration = Duration::from_secs(20);

/// bthf_client_connection_state_t
const SLC_CONNECTED: u32 = 3;
/// BTHF_CLIENT_PEER_FEAT_ECS: the phone answers AT+CLCC.
const PEER_ECS: u32 = 0x40;
/// BTHF_CLIENT_CHLD_FEAT_REL_X: AT+CHLD=1x releases one call.
const CHLD_REL_X: u32 = 0x04;

/// bthf_client_call_action_t
mod chld {
    pub const RELEASE_HELD: u32 = 0; // CHLD=0
    pub const RELEASE_ACTIVE_ACCEPT: u32 = 1; // CHLD=1
    pub const HOLD_ACTIVE_ACCEPT: u32 = 2; // CHLD=2
    pub const MERGE: u32 = 3; // CHLD=3
    pub const RELEASE_X: u32 = 5; // CHLD=1x
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Call {
    pub state: &'static str,
    pub number: String,
    pub incoming: bool,
    pub multiparty: bool,
}

type Dialer = oneshot::Sender<std::result::Result<u32, String>>;

/// What the shim knows about one phone.
#[derive(Default)]
pub struct Phone {
    pub hci: i32,
    pub conn: u32,
    pub peer_feat: u32,
    pub chld_feat: u32,
    pub service: bool,
    pub roaming: bool,
    pub inband: bool,
    pub signal: u8,
    pub battery: u8,
    pub operator: String,
    call: u32,
    callsetup: u32,
    callheld: u32,
    clip: String,
    waiting: String,
    pub calls: BTreeMap<u32, Call>,
    dialers: Vec<Dialer>,
}

pub type TelephonyState = BTreeMap<Address, Phone>;

/// What an event asks the caller to do.
#[derive(Debug, Default, PartialEq)]
pub struct Effects {
    /// Ask the phone for its calls (AT+CLCC).
    pub query: bool,
    /// The calls are now these.
    pub calls: Option<BTreeMap<u32, Call>>,
    /// A command failed (for a pending Dial).
    pub failed: Option<String>,
}

fn state_name(s: u32) -> &'static str {
    match s {
        0 => "active",
        1 => "held",
        2 => "dialing",
        3 => "alerting",
        4 => "incoming",
        5 => "waiting",
        6 => "response_and_hold",
        _ => "disconnected",
    }
}

impl Phone {
    fn ecs(&self) -> bool {
        self.peer_feat & PEER_ECS != 0
    }

    fn idle(&self) -> bool {
        self.call == 0 && self.callsetup == 0 && self.callheld == 0
    }

    pub fn state(&self) -> &'static str {
        match self.conn {
            1 => "connecting",
            2 => "slc_connecting",
            3 => "connected",
            _ => "disconnecting",
        }
    }

    /// Applies one event to the state.
    pub fn apply(&mut self, ev: HfEvent) -> Effects {
        let mut fx = Effects::default();
        let mut calls_may_change = false;
        match ev {
            HfEvent::Connection { state, peer_feat, chld_feat } => {
                self.conn = state;
                if peer_feat != 0 {
                    self.peer_feat = peer_feat;
                }
                if chld_feat != 0 {
                    self.chld_feat = chld_feat;
                }
                if state != SLC_CONNECTED {
                    (self.call, self.callsetup, self.callheld) = (0, 0, 0);
                }
                calls_may_change = true;
            }
            HfEvent::Battery(v) => self.battery = v,
            HfEvent::Signal(v) => self.signal = v,
            HfEvent::Service(v) => self.service = v,
            HfEvent::Roaming(v) => self.roaming = v,
            HfEvent::Inband(v) => self.inband = v,
            HfEvent::Operator(v) => self.operator = v,
            HfEvent::Call(v) => (self.call, calls_may_change) = (v, true),
            HfEvent::CallSetup(v) => {
                self.callsetup = v;
                if v == 0 {
                    self.clip.clear();
                    self.waiting.clear();
                }
                calls_may_change = true;
            }
            HfEvent::CallHeld(v) => (self.callheld, calls_may_change) = (v, true),
            HfEvent::Clip(n) => (self.clip, calls_may_change) = (n, true),
            HfEvent::Waiting(n) => (self.waiting, calls_may_change) = (n, true),
            HfEvent::Calls(list) => {
                // A late answer to a query from before the last call ended.
                if !self.idle() && self.conn == SLC_CONNECTED {
                    fx.calls = Some(self.from_list(list));
                }
            }
            HfEvent::Result { kind, cme } => {
                if kind != 0 {
                    fx.failed = Some(format!("the phone refused (result {kind}, CME {cme})"));
                }
            }
        }
        if calls_may_change {
            if self.conn != SLC_CONNECTED || self.idle() {
                fx.calls = Some(BTreeMap::new());
            } else if self.ecs() {
                fx.query = true;
            } else {
                fx.calls = Some(self.inferred());
            }
        }
        fx
    }

    fn from_list(&self, list: Vec<CurrentCall>) -> BTreeMap<u32, Call> {
        list.into_iter()
            .map(|c| {
                let call = Call {
                    state: state_name(c.state),
                    number: c.number,
                    incoming: c.incoming,
                    multiparty: c.multiparty,
                };
                (c.index, call)
            })
            .collect()
    }

    /// The calls as the indicators tell (phones without +CLCC).
    fn inferred(&self) -> BTreeMap<u32, Call> {
        let old = |i: u32| self.calls.get(&i).map(|c| c.number.clone()).unwrap_or_default();
        let mut m = BTreeMap::new();
        let call = |state, number, incoming| Call { state, number, incoming, multiparty: false };
        let was_incoming = |i: u32| self.calls.get(&i).is_some_and(|c| c.incoming);
        if self.call == 1 || self.callheld != 0 {
            let state = if self.callheld == 2 { "held" } else { "active" };
            m.insert(1, call(state, old(1), was_incoming(1)));
            if self.callheld == 1 {
                m.get_mut(&1).unwrap().state = "held";
                m.insert(2, call("active", old(2), was_incoming(2)));
            }
        }
        let next = m.len() as u32 + 1;
        match self.callsetup {
            1 if m.is_empty() => {
                m.insert(1, call("incoming", self.clip.clone(), true));
            }
            1 => {
                let n = if self.waiting.is_empty() { old(next) } else { self.waiting.clone() };
                m.insert(next, call("waiting", n, true));
            }
            2 => {
                m.insert(next, call("dialing", old(next), false));
            }
            3 => {
                m.insert(next, call("alerting", old(next), false));
            }
            _ => {}
        }
        m
    }
}

fn telephony_path(hci: i32, addr: &Address) -> String {
    format!("{}/telephony0", device_path(hci, addr))
}

fn call_path(hci: i32, addr: &Address, index: u32) -> String {
    format!("{}/call{index}", telephony_path(hci, addr))
}

/// Paths of the Telephony1 objects and calls the shim exports.
pub async fn exported(ctx: &Ctx) -> Vec<String> {
    let st = ctx.state.lock().await;
    let mut out = vec![];
    for (addr, p) in &st.telephony {
        out.push(telephony_path(p.hci, addr));
        out.extend(p.calls.keys().map(|i| call_path(p.hci, addr, *i)));
    }
    out
}

/// The interfaces at one of the paths from [`exported`].
pub async fn props_at(
    os: &zbus::ObjectServer,
    conn: &zbus::Connection,
    path: &str,
) -> Vec<Option<(String, std::collections::HashMap<String, zbus::zvariant::OwnedValue>)>> {
    vec![
        crate::tree::props_of::<Telephony>(os, conn, path).await,
        crate::tree::props_of::<CallObject>(os, conn, path).await,
    ]
}

#[derive(Clone, PartialEq)]
struct Shown {
    state: &'static str,
    service: bool,
    signal: u8,
    roaming: bool,
    battery: u8,
    operator: String,
    inband: bool,
}

fn shown(p: &Phone) -> Shown {
    Shown {
        state: p.state(),
        service: p.service,
        signal: p.signal,
        roaming: p.roaming,
        battery: p.battery,
        operator: p.operator.clone(),
        inband: p.inband,
    }
}

/// Applies an event from the HF socket to state and object tree.
pub async fn handle(ctx: &Ctx, addr: Address, ev: HfEvent) -> zbus::Result<()> {
    debug!("{addr}: HF {ev:?}");
    let gone = matches!(ev, HfEvent::Connection { state: 0, .. });
    let (hci, existed, before, after, old_calls, fx) = {
        let mut st = ctx.state.lock().await;
        let hci = st.devices.keys().find(|(_, a)| *a == addr).map(|(h, _)| *h).unwrap_or(0);
        let existed = st.telephony.contains_key(&addr);
        if !existed && gone {
            return Ok(());
        }
        let p = st.telephony.entry(addr).or_default();
        if !existed {
            p.hci = hci;
        }
        let before = shown(p);
        let old_calls = p.calls.clone();
        let fx = p.apply(ev);
        let after = shown(p);
        (p.hci, existed, before, after, old_calls, fx)
    };
    let os = ctx.conn.object_server();
    let tpath = telephony_path(hci, &addr);

    if let Some(new_calls) = &fx.calls {
        update_calls(ctx, hci, addr, &old_calls, new_calls.clone()).await?;
    }
    if let Some(msg) = &fx.failed {
        let dialers = ctx.state.lock().await.telephony.get_mut(&addr).map(|p| std::mem::take(&mut p.dialers));
        for d in dialers.unwrap_or_default() {
            let _ = d.send(Err(msg.clone()));
        }
    }

    if gone {
        let dialers = ctx.state.lock().await.telephony.remove(&addr).map(|p| p.dialers).unwrap_or_default();
        for d in dialers {
            let _ = d.send(Err("the phone disconnected".into()));
        }
        if let Ok(iface) = os.interface::<_, Telephony>(tpath.as_str()).await {
            iface.get().await.state_changed(iface.signal_emitter()).await?;
        }
        os.remove::<Telephony, _>(tpath.as_str()).await?;
        info!("{addr}: Telephony1 gone");
        return Ok(());
    }
    if !existed {
        os.at(tpath.as_str(), Telephony { ctx: ctx.clone(), addr }).await?;
        info!("{addr}: Telephony1 at {tpath}");
    } else if before != after {
        let iface = os.interface::<_, Telephony>(tpath.as_str()).await?;
        let t = iface.get().await;
        let em = iface.signal_emitter();
        if before.state != after.state {
            t.state_changed(em).await?;
        }
        if before.service != after.service {
            t.service_changed(em).await?;
        }
        if before.signal != after.signal {
            t.signal_changed(em).await?;
        }
        if before.roaming != after.roaming {
            t.roaming_changed(em).await?;
        }
        if before.battery != after.battery {
            t.batt_chg_changed(em).await?;
        }
        if before.operator != after.operator {
            t.operator_name_changed(em).await?;
        }
        if before.inband != after.inband {
            t.inband_ringtone_changed(em).await?;
        }
    }
    if fx.query {
        let _ = ctx.backend.hf_command(format!("query_calls {addr}")).await;
    }
    Ok(())
}

/// Brings the Call1 objects in line with `new`.
async fn update_calls(
    ctx: &Ctx,
    hci: i32,
    addr: Address,
    old: &BTreeMap<u32, Call>,
    new: BTreeMap<u32, Call>,
) -> zbus::Result<()> {
    let os = ctx.conn.object_server();
    let dialers = {
        let mut st = ctx.state.lock().await;
        let Some(p) = st.telephony.get_mut(&addr) else { return Ok(()) };
        p.calls = new.clone();
        // A new outgoing call answers the oldest Dial.
        let outgoing = new.iter().any(|(i, c)| !old.contains_key(i) && !c.incoming);
        if outgoing && !p.dialers.is_empty() {
            let i = *new.iter().find(|(i, c)| !old.contains_key(i) && !c.incoming).unwrap().0;
            Some((p.dialers.remove(0), i))
        } else {
            None
        }
    };
    // Gone calls: State "disconnected" (the getter finds no call), then away.
    for i in old.keys().filter(|i| !new.contains_key(i)) {
        let path = call_path(hci, &addr, *i);
        if let Ok(iface) = os.interface::<_, CallObject>(path.as_str()).await {
            iface.get().await.state_changed(iface.signal_emitter()).await?;
        }
        os.remove::<CallObject, _>(path.as_str()).await?;
        info!("{addr}: call {i} ended");
    }
    for (i, c) in &new {
        let path = call_path(hci, &addr, *i);
        match old.get(i) {
            None => {
                os.at(path.as_str(), CallObject { ctx: ctx.clone(), addr, index: *i }).await?;
                info!("{addr}: call {i} {} {}", c.state, c.number);
            }
            Some(o) if o != c => {
                let iface = os.interface::<_, CallObject>(path.as_str()).await?;
                let obj = iface.get().await;
                let em = iface.signal_emitter();
                if o.state != c.state {
                    obj.state_changed(em).await?;
                }
                if o.number != c.number {
                    obj.line_identification_changed(em).await?;
                }
                if o.multiparty != c.multiparty {
                    obj.multiparty_changed(em).await?;
                }
            }
            Some(_) => {}
        }
    }
    if let Some((d, i)) = dialers {
        let _ = d.send(Ok(i));
    }
    Ok(())
}

/// "tel:+49 151" → "+49151"; empty for a redial. bluetoothd accepts
/// [0-9+*#,ABCD], at most 80.
pub fn parse_uri(uri: &str) -> Result<String> {
    let number = match uri.split_once(':') {
        Some((scheme, n)) if scheme.eq_ignore_ascii_case("tel") => n,
        None if uri.is_empty() => "",
        _ => return Err(BluezError::InvalidArguments(format!("not a tel: URI: {uri:?}"))),
    };
    let number: String = number.chars().filter(|c| !matches!(c, ' ' | '-' | '(' | ')' | '/')).collect();
    let ok = number.len() <= 80 && number.chars().all(|c| c.is_ascii_digit() || "+*#,ABCD".contains(c));
    if !ok {
        return Err(BluezError::InvalidArguments(format!("not a phone number: {number:?}")));
    }
    Ok(number)
}

// ---------------------------------------------------------------------------
// D-Bus objects

pub struct Telephony {
    ctx: Ctx,
    addr: Address,
}

impl Telephony {
    async fn with<T>(&self, f: impl FnOnce(&Phone) -> T) -> Option<T> {
        self.ctx.state.lock().await.telephony.get(&self.addr).map(f)
    }

    /// The phone's calls, after checking it is connected.
    async fn calls(&self) -> Result<BTreeMap<u32, Call>> {
        match self.with(|p| (p.conn, p.calls.clone())).await {
            Some((SLC_CONNECTED, calls)) => Ok(calls),
            _ => Err(BluezError::InvalidState("the phone is not connected".into())),
        }
    }

    async fn send(&self, cmd: &str, arg: &str) -> Result<()> {
        let line = if arg.is_empty() { format!("{cmd} {}", self.addr) } else { format!("{cmd} {} {arg}", self.addr) };
        self.ctx.backend.hf_command(line).await
    }

    async fn chld(&self, action: u32) -> Result<()> {
        self.send("chld", &action.to_string()).await
    }

    fn need(calls: &BTreeMap<u32, Call>, states: &[&str]) -> Result<()> {
        if calls.values().any(|c| states.contains(&c.state)) {
            Ok(())
        } else {
            Err(BluezError::InvalidState(format!("no {} call", states.join("/"))))
        }
    }
}

#[interface(name = "org.bluez.Telephony1")]
impl Telephony {
    async fn dial(&self, uri: String) -> Result<OwnedObjectPath> {
        let number = parse_uri(&uri)?;
        self.calls().await?;
        let (tx, rx) = oneshot::channel();
        let hci = {
            let mut st = self.ctx.state.lock().await;
            let p = st.telephony.get_mut(&self.addr).ok_or_else(|| BluezError::InvalidState("gone".into()))?;
            p.dialers.push(tx);
            p.hci
        };
        self.send("dial", &number).await?;
        match tokio::time::timeout(DIAL_TIMEOUT, rx).await {
            Ok(Ok(Ok(index))) => Ok(OwnedObjectPath::try_from(call_path(hci, &self.addr, index)).map_err(zbus::Error::from)?),
            Ok(Ok(Err(msg))) => Err(BluezError::Failed(msg)),
            _ => Err(BluezError::Failed("the phone did not start the call".into())),
        }
    }

    async fn swap_calls(&self) -> Result<()> {
        Self::need(&self.calls().await?, &["held"])?;
        self.chld(chld::HOLD_ACTIVE_ACCEPT).await
    }

    async fn release_and_answer(&self) -> Result<()> {
        Self::need(&self.calls().await?, &["waiting", "held"])?;
        self.chld(chld::RELEASE_ACTIVE_ACCEPT).await
    }

    async fn release_and_swap(&self) -> Result<()> {
        Self::need(&self.calls().await?, &["held"])?;
        self.chld(chld::RELEASE_ACTIVE_ACCEPT).await
    }

    async fn hold_and_answer(&self) -> Result<()> {
        Self::need(&self.calls().await?, &["waiting"])?;
        self.chld(chld::HOLD_ACTIVE_ACCEPT).await
    }

    async fn hangup_all(&self) -> Result<()> {
        let calls = self.calls().await?;
        let others = calls.values().any(|c| matches!(c.state, "held" | "waiting"));
        let current = calls.values().any(|c| !matches!(c.state, "held" | "waiting"));
        if current || !others {
            self.send("hangup", "").await?;
        }
        if others {
            self.chld(chld::RELEASE_HELD).await?;
        }
        Ok(())
    }

    async fn hangup_active(&self) -> Result<()> {
        let calls = self.calls().await?;
        Self::need(&calls, &["active", "dialing", "alerting"])?;
        if calls.values().any(|c| matches!(c.state, "held" | "waiting")) {
            self.chld(chld::RELEASE_ACTIVE_ACCEPT).await
        } else {
            self.send("hangup", "").await
        }
    }

    async fn hangup_held(&self) -> Result<()> {
        Self::need(&self.calls().await?, &["held", "waiting"])?;
        self.chld(chld::RELEASE_HELD).await
    }

    async fn create_multiparty(&self) -> Result<Vec<OwnedObjectPath>> {
        let calls = self.calls().await?;
        Self::need(&calls, &["held"])?;
        self.chld(chld::MERGE).await?;
        let hci = self.with(|p| p.hci).await.unwrap_or(0);
        Ok(calls
            .keys()
            .filter_map(|i| OwnedObjectPath::try_from(call_path(hci, &self.addr, *i)).ok())
            .collect())
    }

    async fn send_tones(&self, tones: String) -> Result<()> {
        Self::need(&self.calls().await?, &["active"])?;
        if tones.is_empty() || !tones.chars().all(|c| c.is_ascii_digit() || "*#ABCD".contains(c)) {
            return Err(BluezError::InvalidArguments(format!("not DTMF tones: {tones:?}")));
        }
        for c in tones.chars() {
            self.send("dtmf", &c.to_string()).await?;
        }
        Ok(())
    }

    #[zbus(property, name = "UUID")]
    async fn uuid(&self) -> String {
        HFP_AG_UUID.into()
    }

    #[zbus(property, name = "SupportedURISchemes")]
    async fn supported_uri_schemes(&self) -> Vec<String> {
        vec!["tel".into()]
    }

    #[zbus(property)]
    async fn state(&self) -> String {
        self.with(|p| p.state()).await.unwrap_or("disconnecting").into()
    }

    #[zbus(property)]
    async fn service(&self) -> bool {
        self.with(|p| p.service).await.unwrap_or(false)
    }

    #[zbus(property)]
    async fn signal(&self) -> u8 {
        self.with(|p| p.signal).await.unwrap_or(0)
    }

    #[zbus(property)]
    async fn roaming(&self) -> bool {
        self.with(|p| p.roaming).await.unwrap_or(false)
    }

    #[zbus(property)]
    async fn batt_chg(&self) -> u8 {
        self.with(|p| p.battery).await.unwrap_or(0)
    }

    #[zbus(property)]
    async fn operator_name(&self) -> String {
        self.with(|p| p.operator.clone()).await.unwrap_or_default()
    }

    #[zbus(property)]
    async fn inband_ringtone(&self) -> bool {
        self.with(|p| p.inband).await.unwrap_or(false)
    }
}

pub struct CallObject {
    ctx: Ctx,
    addr: Address,
    index: u32,
}

impl CallObject {
    async fn call(&self) -> Option<(Call, u32, usize)> {
        let st = self.ctx.state.lock().await;
        let p = st.telephony.get(&self.addr)?;
        Some((p.calls.get(&self.index)?.clone(), p.chld_feat, p.calls.len()))
    }

    async fn send(&self, cmd: &str, arg: &str) -> Result<()> {
        let line = if arg.is_empty() { format!("{cmd} {}", self.addr) } else { format!("{cmd} {} {arg}", self.addr) };
        self.ctx.backend.hf_command(line).await
    }
}

#[interface(name = "org.bluez.Call1")]
impl CallObject {
    async fn answer(&self) -> Result<()> {
        let (call, _, _) = self.call().await.ok_or_else(|| BluezError::InvalidState("the call ended".into()))?;
        match call.state {
            "incoming" => self.send("answer", "").await,
            "waiting" => self.send("chld", &chld::HOLD_ACTIVE_ACCEPT.to_string()).await,
            s => Err(BluezError::InvalidState(format!("the call is {s}"))),
        }
    }

    async fn hangup(&self) -> Result<()> {
        let (call, chld_feat, n) =
            self.call().await.ok_or_else(|| BluezError::InvalidState("the call ended".into()))?;
        match call.state {
            "waiting" => self.send("chld", &chld::RELEASE_HELD.to_string()).await,
            "incoming" | "dialing" | "alerting" => self.send("hangup", "").await,
            _ if n == 1 => self.send("hangup", "").await,
            _ if chld_feat & CHLD_REL_X != 0 => {
                self.send("chld", &format!("{} {}", chld::RELEASE_X, self.index)).await
            }
            "held" => self.send("chld", &chld::RELEASE_HELD.to_string()).await,
            _ => self.send("chld", &chld::RELEASE_ACTIVE_ACCEPT.to_string()).await,
        }
    }

    #[zbus(property)]
    async fn line_identification(&self) -> String {
        self.call().await.map(|c| c.0.number).unwrap_or_default()
    }

    #[zbus(property)]
    async fn name(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    async fn multiparty(&self) -> bool {
        self.call().await.is_some_and(|c| c.0.multiparty)
    }

    #[zbus(property)]
    async fn state(&self) -> String {
        self.call().await.map(|c| c.0.state).unwrap_or("disconnected").into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connected(peer_feat: u32) -> Phone {
        let mut p = Phone::default();
        p.apply(HfEvent::Connection { state: 3, peer_feat, chld_feat: 0x7f });
        p
    }

    fn cc(index: u32, incoming: bool, state: u32, number: &str) -> CurrentCall {
        CurrentCall { index, incoming, state, multiparty: false, number: number.into() }
    }

    #[test]
    fn with_clcc_the_list_is_the_truth() {
        let mut p = connected(0x40);
        let fx = p.apply(HfEvent::CallSetup(1));
        assert!(fx.query);
        assert_eq!(fx.calls, None);
        let fx = p.apply(HfEvent::Calls(vec![cc(1, true, 4, "+49151")]));
        let calls = fx.calls.unwrap();
        assert_eq!(calls[&1].state, "incoming");
        assert_eq!(calls[&1].number, "+49151");
        p.calls = calls;
        p.apply(HfEvent::Call(1));
        // The last call ended: no query needed.
        p.apply(HfEvent::CallSetup(0));
        let fx = p.apply(HfEvent::Call(0));
        assert_eq!(fx.calls, Some(BTreeMap::new()));
        assert!(!fx.query);
        // A late list for an ended call is ignored.
        let fx = p.apply(HfEvent::Calls(vec![cc(1, true, 0, "+49151")]));
        assert_eq!(fx.calls, None);
    }

    #[test]
    fn without_clcc_calls_come_from_indicators() {
        let mut p = connected(0);
        p.apply(HfEvent::Clip("0531".into()));
        let fx = p.apply(HfEvent::CallSetup(1));
        let calls = fx.calls.unwrap();
        assert_eq!(calls[&1], Call { state: "incoming", number: "0531".into(), incoming: true, multiparty: false });
        p.calls = calls;
        p.apply(HfEvent::Call(1));
        let fx = p.apply(HfEvent::CallSetup(0));
        let calls = fx.calls.unwrap();
        assert_eq!(calls[&1].state, "active");
        assert_eq!(calls[&1].number, "0531");
        p.calls = calls;
        let fx = p.apply(HfEvent::CallSetup(2));
        let calls = fx.calls.unwrap();
        assert_eq!(calls[&2].state, "dialing");
        assert!(!calls[&2].incoming);
        p.calls = calls;
        p.apply(HfEvent::CallSetup(0));
        let fx = p.apply(HfEvent::CallHeld(1));
        let calls = fx.calls.unwrap();
        assert_eq!((calls[&1].state, calls[&2].state), ("held", "active"));
    }

    #[test]
    fn disconnect_drops_calls() {
        let mut p = connected(0);
        p.apply(HfEvent::Call(1));
        let fx = p.apply(HfEvent::Connection { state: 0, peer_feat: 0, chld_feat: 0 });
        assert_eq!(fx.calls, Some(BTreeMap::new()));
        assert_eq!(p.state(), "disconnecting");
    }

    #[test]
    fn uris() {
        assert_eq!(parse_uri("tel:+49 151 123-45").unwrap(), "+4915112345");
        assert_eq!(parse_uri("TEL:*100#").unwrap(), "*100#");
        assert_eq!(parse_uri("").unwrap(), "");
        assert_eq!(parse_uri("tel:").unwrap(), "");
        assert!(parse_uri("sip:a@b").is_err());
        assert!(parse_uri("tel:12;x").is_err());
        assert!(parse_uri("+49151").is_err());
    }
}
