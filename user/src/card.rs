//! A headset as a PipeWire device ("card") with profiles, so that
//! pavucontrol and the desktop's sound settings show it under
//! "Configuration" and switch between A2DP (AAC or SBC), HFP and off, as
//! they do for bluetoothd's headsets.
//!
//! PipeWire devices are SPA objects: we implement the `spa_device`
//! interface (add_listener, sync, enum_params, set_param) and export it
//! with `pw_core_export`; PipeWire's client-device module makes it a
//! global. Its params are EnumProfile (the profiles the headset offers) and
//! Profile (the active one). The headset's nodes carry `device.id`, so
//! pipewire-pulse shows them as the card's sink and source.
//!
//! The profile does not create or remove nodes: the sink and the microphone
//! stay, and the profile says what runs underneath (A2DP with a codec, a
//! call over SCO, nothing). Choosing one goes to the Floss side
//! (`Up::Profile`), which reports back what is active (`Cmd::Profile`).

use pipewire as pw;
use pw::spa;
use spa::pod::{Object, Property, PropertyFlags, Value};
use spa::sys as spa_sys;
use std::cell::RefCell;
use std::ffi::{c_char, c_int, c_void, CString};
use std::ptr;

/// The profiles a headset can have. The index is fixed per profile, so
/// that a stored choice keeps its meaning.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Profile {
    Off,
    A2dpAac,
    A2dpSbc,
    Hfp,
}

impl Profile {
    pub const ALL: [Profile; 4] = [Profile::Off, Profile::A2dpAac, Profile::A2dpSbc, Profile::Hfp];

    pub fn index(self) -> u32 {
        match self {
            Profile::Off => 0,
            Profile::A2dpAac => 1,
            Profile::A2dpSbc => 2,
            Profile::Hfp => 3,
        }
    }

    pub fn from_index(i: u32) -> Option<Profile> {
        Profile::ALL.into_iter().find(|p| p.index() == i)
    }

    /// bluetoothd's (spa-bluez5) names, which WirePlumber and the desktops
    /// know.
    pub fn name(self) -> &'static str {
        match self {
            Profile::Off => "off",
            Profile::A2dpAac => "a2dp-sink-aac",
            Profile::A2dpSbc => "a2dp-sink-sbc",
            Profile::Hfp => "headset-head-unit",
        }
    }

    pub fn from_name(n: &str) -> Option<Profile> {
        Profile::ALL.into_iter().find(|p| p.name() == n)
    }

    pub fn description(self) -> &'static str {
        match self {
            Profile::Off => "Off",
            Profile::A2dpAac => "High Fidelity Playback (A2DP Sink, codec AAC)",
            Profile::A2dpSbc => "High Fidelity Playback (A2DP Sink, codec SBC)",
            Profile::Hfp => "Headset Head Unit (HSP/HFP)",
        }
    }

    /// The session manager picks the highest by default.
    fn priority(self) -> i32 {
        match self {
            Profile::Off => 0,
            Profile::A2dpAac => 40,
            Profile::A2dpSbc => 30,
            Profile::Hfp => 20,
        }
    }

    pub fn is_a2dp(self) -> bool {
        matches!(self, Profile::A2dpAac | Profile::A2dpSbc)
    }
}

/// What a headset offers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Offer {
    pub aac: bool,
    pub hfp: bool,
}

impl Offer {
    pub fn profiles(self) -> Vec<Profile> {
        Profile::ALL
            .into_iter()
            .filter(|p| match p {
                Profile::A2dpAac => self.aac,
                Profile::Hfp => self.hfp,
                _ => true,
            })
            .collect()
    }
}

fn serialize(v: &Value) -> Vec<u8> {
    spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), v)
        .map(|(c, _)| c.into_inner())
        .unwrap_or_default()
}

/// One EnumProfile or Profile object.
pub fn profile_pod(param: u32, p: Profile, save: bool) -> Vec<u8> {
    let prop = |key: u32, value: Value| Property { key, flags: PropertyFlags::empty(), value };
    let mut properties = vec![
        prop(spa_sys::SPA_PARAM_PROFILE_index, Value::Int(p.index() as i32)),
        prop(spa_sys::SPA_PARAM_PROFILE_name, Value::String(p.name().into())),
        prop(spa_sys::SPA_PARAM_PROFILE_description, Value::String(p.description().into())),
        prop(spa_sys::SPA_PARAM_PROFILE_priority, Value::Int(p.priority())),
        prop(spa_sys::SPA_PARAM_PROFILE_available, Value::Id(spa::utils::Id(spa_sys::SPA_PARAM_AVAILABILITY_yes))),
    ];
    if param == spa_sys::SPA_PARAM_Profile {
        properties.push(prop(spa_sys::SPA_PARAM_PROFILE_save, Value::Bool(save)));
    }
    serialize(&Value::Object(Object { type_: spa_sys::SPA_TYPE_OBJECT_ParamProfile, id: param, properties }))
}

/// The profile a Profile pod selects: by index, else by name.
pub fn parse_profile(bytes: &[u8]) -> Option<(Profile, bool)> {
    let (_, v) = spa::pod::deserialize::PodDeserializer::deserialize_any_from(bytes).ok()?;
    let Value::Object(o) = v else { return None };
    let mut found = None;
    let mut save = false;
    for p in o.properties {
        match (p.key, p.value) {
            (spa_sys::SPA_PARAM_PROFILE_index, Value::Int(i)) => found = found.or(Profile::from_index(i as u32)),
            (spa_sys::SPA_PARAM_PROFILE_name, Value::String(s)) => found = found.or(Profile::from_name(&s)),
            (spa_sys::SPA_PARAM_PROFILE_save, Value::Bool(b)) => save = b,
            _ => {}
        }
    }
    found.map(|p| (p, save))
}

// ---------------------------------------------------------------------------
// The SPA device

/// A client set a profile; the flag is its `save` (a user chose it).
type OnSelect = Box<dyn Fn(Profile, bool)>;
/// The global id, or None if PipeWire refused the device (then the nodes
/// go without one).
type OnBound = Box<dyn FnOnce(Option<u32>)>;

/// Lives in a Box: PipeWire keeps pointers to `device` and `hooks`.
struct Inner {
    device: spa_sys::spa_device,
    hooks: spa_sys::spa_hook_list,
    params: [spa_sys::spa_param_info; 2],
    _props: Vec<CString>,
    items: Vec<spa_sys::spa_dict_item>,
    dict: spa_sys::spa_dict,
    state: RefCell<State>,
    proxy_hook: spa_sys::spa_hook,
}

struct State {
    offer: Offer,
    active: Profile,
    save: bool,
    on_select: OnSelect,
    on_bound: Option<OnBound>,
}

static METHODS: spa_sys::spa_device_methods = spa_sys::spa_device_methods {
    version: spa_sys::SPA_VERSION_DEVICE_METHODS,
    add_listener: Some(add_listener),
    sync: Some(sync),
    enum_params: Some(enum_params),
    set_param: Some(set_param),
};

static PROXY_EVENTS: pw::sys::pw_proxy_events = pw::sys::pw_proxy_events {
    version: pw::sys::PW_VERSION_PROXY_EVENTS,
    destroy: None,
    bound: Some(proxy_bound),
    removed: None,
    done: None,
    error: Some(proxy_error),
    bound_props: None,
};

/// Each listener's callbacks, in list order. The next link is read before
/// the call, so a callback may remove its own hook.
unsafe fn each_hook(inner: *mut Inner, mut f: impl FnMut(&spa_sys::spa_device_events, *mut c_void)) {
    let head = ptr::addr_of_mut!((*inner).hooks.list);
    let mut link = (*head).next;
    while link != head {
        let next = (*link).next;
        let hook = link as *mut spa_sys::spa_hook;
        let events = (*hook).cb.funcs as *const spa_sys::spa_device_events;
        if !events.is_null() {
            f(&*events, (*hook).cb.data);
        }
        link = next;
    }
}

impl Inner {
    fn info(&self, mask: u64) -> spa_sys::spa_device_info {
        spa_sys::spa_device_info {
            version: spa_sys::SPA_VERSION_DEVICE_INFO,
            change_mask: mask,
            flags: 0,
            props: &self.dict,
            params: self.params.as_ptr() as *mut _,
            n_params: self.params.len() as u32,
        }
    }
}

unsafe extern "C" fn add_listener(
    object: *mut c_void,
    listener: *mut spa_sys::spa_hook,
    events: *const spa_sys::spa_device_events,
    data: *mut c_void,
) -> c_int {
    let inner = object as *mut Inner;
    ptr::write_bytes(listener, 0, 1);
    (*listener).cb.funcs = events as *const c_void;
    (*listener).cb.data = data;
    // spa_list_append; the owner removes it with spa_hook_remove.
    let head = ptr::addr_of_mut!((*inner).hooks.list);
    let link = ptr::addr_of_mut!((*listener).link);
    (*link).prev = (*head).prev;
    (*link).next = head;
    (*(*head).prev).next = link;
    (*head).prev = link;
    // The new listener gets the whole info at once.
    let info = (*inner).info(
        (spa_sys::SPA_DEVICE_CHANGE_MASK_PROPS | spa_sys::SPA_DEVICE_CHANGE_MASK_PARAMS) as u64,
    );
    if let Some(f) = (*events).info {
        f(data, &info);
    }
    0
}

unsafe extern "C" fn sync(object: *mut c_void, seq: c_int) -> c_int {
    each_hook(object as *mut Inner, |e, d| {
        if let Some(f) = e.result {
            f(d, seq, 0, 0, ptr::null());
        }
    });
    0
}

unsafe extern "C" fn enum_params(
    object: *mut c_void,
    seq: c_int,
    id: u32,
    start: u32,
    max: u32,
    _filter: *const spa_sys::spa_pod,
) -> c_int {
    let inner = object as *mut Inner;
    let pods: Vec<Vec<u8>> = {
        let st = (*inner).state.borrow();
        match id {
            spa_sys::SPA_PARAM_EnumProfile => {
                st.offer.profiles().into_iter().map(|p| profile_pod(id, p, false)).collect()
            }
            spa_sys::SPA_PARAM_Profile => vec![profile_pod(id, st.active, st.save)],
            _ => return -libc::ENOENT,
        }
    };
    let max = if max == 0 { u32::MAX } else { max };
    for (i, mut pod) in pods.into_iter().enumerate().skip(start as usize).take(max as usize) {
        let result = spa_sys::spa_result_device_params {
            id,
            index: i as u32,
            next: i as u32 + 1,
            param: pod.as_mut_ptr() as *mut spa_sys::spa_pod,
        };
        each_hook(inner, |e, d| {
            if let Some(f) = e.result {
                f(d, seq, 0, spa_sys::SPA_RESULT_TYPE_DEVICE_PARAMS, &result as *const _ as *const c_void);
            }
        });
    }
    0
}

unsafe extern "C" fn set_param(object: *mut c_void, id: u32, _flags: u32, param: *const spa_sys::spa_pod) -> c_int {
    if id != spa_sys::SPA_PARAM_Profile || param.is_null() {
        return -libc::ENOENT;
    }
    let size = std::mem::size_of::<spa_sys::spa_pod>() + (*param).size as usize;
    let bytes = std::slice::from_raw_parts(param as *const u8, size);
    let Some((p, save)) = parse_profile(bytes) else { return -libc::EINVAL };
    let inner = object as *mut Inner;
    let st = (*inner).state.borrow();
    if !st.offer.profiles().contains(&p) {
        return -libc::EINVAL;
    }
    (st.on_select)(p, save);
    0
}

unsafe extern "C" fn proxy_bound(data: *mut c_void, global_id: u32) {
    let inner = data as *mut Inner;
    let f = (*inner).state.borrow_mut().on_bound.take();
    if let Some(f) = f {
        f(Some(global_id));
    }
}

unsafe extern "C" fn proxy_error(data: *mut c_void, _seq: c_int, res: c_int, message: *const c_char) {
    let msg = if message.is_null() { "".into() } else { std::ffi::CStr::from_ptr(message).to_string_lossy() };
    log::warn!("PipeWire refused the headset device: {msg} ({res})");
    let inner = data as *mut Inner;
    let f = (*inner).state.borrow_mut().on_bound.take();
    if let Some(f) = f {
        f(None);
    }
}

/// One exported headset device. Dropping it removes the device.
pub struct Card {
    inner: Box<Inner>,
    proxy: *mut pw::sys::pw_proxy,
}

impl Card {
    /// Exports the device. `on_bound` runs with its global id once PipeWire
    /// has it (create the nodes then, with `device.id`); `on_select` runs
    /// when a client picks a profile.
    pub fn new(
        core: &pw::core::CoreRc,
        addr: &str,
        name: &str,
        offer: Offer,
        active: Profile,
        on_select: OnSelect,
        on_bound: OnBound,
    ) -> Result<Card, pw::Error> {
        let id = addr.replace(':', "_");
        let pairs = [
            ("device.name", format!("floss_card.{id}")),
            ("device.description", name.to_string()),
            ("device.nick", name.to_string()),
            ("device.alias", name.to_string()),
            ("media.class", "Audio/Device".to_string()),
            ("device.api", "floss".to_string()),
            ("device.bus", "bluetooth".to_string()),
            ("device.form-factor", "headset".to_string()),
            ("device.icon-name", "audio-headset-bluetooth".to_string()),
            ("api.bluez5.address", addr.to_string()),
        ];
        let props: Vec<CString> = pairs
            .iter()
            .flat_map(|(k, v)| [CString::new(*k).unwrap(), CString::new(v.replace('\0', "")).unwrap()])
            .collect();
        let items: Vec<spa_sys::spa_dict_item> = props
            .chunks(2)
            .map(|kv| spa_sys::spa_dict_item { key: kv[0].as_ptr(), value: kv[1].as_ptr() })
            .collect();
        let param = |id| spa_sys::spa_param_info {
            id,
            flags: spa_sys::SPA_PARAM_INFO_READ | if id == spa_sys::SPA_PARAM_Profile { spa_sys::SPA_PARAM_INFO_WRITE } else { 0 },
            user: 0,
            seq: 0,
            padding: [0; 4],
        };
        let mut inner = Box::new(Inner {
            device: unsafe { std::mem::zeroed() },
            hooks: unsafe { std::mem::zeroed() },
            params: [param(spa_sys::SPA_PARAM_EnumProfile), param(spa_sys::SPA_PARAM_Profile)],
            _props: props,
            items,
            dict: unsafe { std::mem::zeroed() },
            state: RefCell::new(State { offer, active, save: false, on_select, on_bound: Some(on_bound) }),
            proxy_hook: unsafe { std::mem::zeroed() },
        });
        let p: *mut Inner = &mut *inner;
        unsafe {
            (*p).dict = spa_sys::spa_dict { flags: 0, n_items: (*p).items.len() as u32, items: (*p).items.as_ptr() };
            let head = ptr::addr_of_mut!((*p).hooks.list);
            (*head).next = head;
            (*head).prev = head;
            (*p).device.iface = spa_sys::spa_interface {
                type_: c"Spa:Pointer:Interface:Device".as_ptr() as *const c_char,
                version: spa_sys::SPA_VERSION_DEVICE,
                cb: spa_sys::spa_callbacks { funcs: &METHODS as *const _ as *const c_void, data: p as *mut c_void },
            };
            let proxy = pw::sys::pw_core_export(
                core.as_raw_ptr(),
                c"Spa:Pointer:Interface:Device".as_ptr(),
                &(*p).dict as *const _ as *const _,
                ptr::addr_of_mut!((*p).device) as *mut c_void,
                0,
            );
            if proxy.is_null() {
                return Err(pw::Error::CreationFailed);
            }
            pw::sys::pw_proxy_add_listener(
                proxy,
                ptr::addr_of_mut!((*p).proxy_hook) as *mut _,
                &PROXY_EVENTS,
                p as *mut c_void,
            );
            Ok(Card { inner, proxy })
        }
    }

    /// The offer or the active profile changed: tell the listeners.
    pub fn update(&self, offer: Offer, active: Profile, save: bool) {
        let p = &*self.inner as *const Inner as *mut Inner;
        unsafe {
            let (offer_changed, active_changed) = {
                let mut st = (*p).state.borrow_mut();
                let r = (st.offer != offer, st.active != active || st.save != save);
                st.offer = offer;
                st.active = active;
                st.save = save;
                r
            };
            if !offer_changed && !active_changed {
                return;
            }
            // Flipping SPA_PARAM_INFO_SERIAL tells listeners to enumerate
            // the param again.
            if offer_changed {
                (*p).params[0].flags ^= spa_sys::SPA_PARAM_INFO_SERIAL;
            }
            (*p).params[1].flags ^= spa_sys::SPA_PARAM_INFO_SERIAL;
            let info = (*p).info(spa_sys::SPA_DEVICE_CHANGE_MASK_PARAMS as u64);
            each_hook(p, |e, d| {
                if let Some(f) = e.info {
                    f(d, &info);
                }
            });
        }
    }
}

impl Drop for Card {
    fn drop(&mut self) {
        unsafe {
            // Our hook in the proxy's list first, then the proxy (which
            // removes its listener from our list).
            let link = ptr::addr_of_mut!(self.inner.proxy_hook.link);
            if !(*link).next.is_null() {
                (*(*link).prev).next = (*link).next;
                (*(*link).next).prev = (*link).prev;
            }
            pw::sys::pw_proxy_destroy(self.proxy);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offers() {
        let all = Offer { aac: true, hfp: true }.profiles();
        assert_eq!(all, Profile::ALL);
        let sbc_only = Offer { aac: false, hfp: false }.profiles();
        assert_eq!(sbc_only, [Profile::Off, Profile::A2dpSbc]);
        for p in Profile::ALL {
            assert_eq!(Profile::from_index(p.index()), Some(p));
            assert_eq!(Profile::from_name(p.name()), Some(p));
        }
    }

    #[test]
    fn pods_round_trip() {
        let pod = profile_pod(spa_sys::SPA_PARAM_Profile, Profile::Hfp, true);
        assert_eq!(parse_profile(&pod), Some((Profile::Hfp, true)));
        let pod = profile_pod(spa_sys::SPA_PARAM_EnumProfile, Profile::A2dpSbc, false);
        assert_eq!(parse_profile(&pod), Some((Profile::A2dpSbc, false)));
        assert_eq!(parse_profile(&[1, 2, 3]), None);
    }
}
