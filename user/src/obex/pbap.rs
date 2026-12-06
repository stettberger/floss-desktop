//! Phonebook Access, client side (PCE): the phone's contacts and call
//! history as obexd's `org.bluez.obex.PhonebookAccess1` on a client
//! session (CreateSession with Target "pbap").
//!
//! Android implements the server (PSE) in its Bluetooth app and asks the
//! user once whether the computer may read contacts; until then requests
//! are refused (Forbidden).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use zbus::interface;
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

use super::proto::{self, app_params, parse_app_params, Header};
use super::service::{exchange, transfer, ClientRef, Error, Shared};
use super::xml;

pub const PSE_UUID16: u16 = 0x112F;
/// The PSE's service class, as CreateSession may name it.
pub const PSE_UUID: &str = "0000112f-0000-1000-8000-00805f9b34fb";
/// The OBEX Target of the PBAP service.
const TARGET: &str = "796135f0-f0c5-11d8-0966-0800200c9a66";

/// Application parameter tags (PBAP 1.2, 6.2.1).
mod tag {
    pub const ORDER: u8 = 0x01;
    pub const SEARCH_VALUE: u8 = 0x02;
    pub const SEARCH_ATTRIBUTE: u8 = 0x03;
    pub const MAX_LIST_COUNT: u8 = 0x04;
    pub const LIST_START_OFFSET: u8 = 0x05;
    pub const PROPERTY_SELECTOR: u8 = 0x06;
    pub const FORMAT: u8 = 0x07;
    pub const PHONEBOOK_SIZE: u8 = 0x08;
    pub const SUPPORTED_FEATURES: u8 = 0x10;
}

/// vCard properties in the order of their bits in PropertySelector.
const FIELDS: &[&str] = &[
    "VERSION", "FN", "N", "PHOTO", "BDAY", "ADR", "LABEL", "TEL", "EMAIL", "MAILER", "TZ", "GEO", "TITLE", "ROLE",
    "LOGO", "AGENT", "ORG", "NOTE", "REV", "SOUND", "URL", "UID", "KEY", "NICKNAME", "CATEGORIES", "PROID",
    "CLASS", "SORT-STRING", "X-IRMC-CALL-DATETIME", "X-BT-SPEEDDIALKEY", "X-BT-UCI", "X-BT-UID",
];

const PHONEBOOKS: &[&str] = &["pb", "ich", "och", "mch", "cch", "spd", "fav"];

/// CONNECT headers: the PBAP Target, and our features (download and
/// browsing, the rest left to the phone's defaults).
pub fn connect_headers() -> Vec<Header> {
    vec![
        Header::Target(proto::uuid_bytes(TARGET)),
        app_params(&[(tag::SUPPORTED_FEATURES, 0x0000_0003u32.to_be_bytes().to_vec())]),
    ]
}

/// The folder Select goes to: (path components, folder as obexd shows it).
fn folder_for(location: &str, phonebook: &str) -> Result<(Vec<String>, String), Error> {
    let pb = phonebook.to_lowercase();
    if !PHONEBOOKS.contains(&pb.as_str()) {
        return Err(Error::InvalidArguments(format!("phonebook {phonebook:?} (one of {})", PHONEBOOKS.join(", "))));
    }
    let mut parts: Vec<String> = match location.to_lowercase().as_str() {
        "" | "int" | "internal" => vec![],
        "sim1" => vec!["SIM1".into()],
        _ => return Err(Error::InvalidArguments(format!("location {location:?} (int or sim1)"))),
    };
    parts.push("telecom".into());
    parts.push(pb);
    let shown = format!("/{}", parts.join("/"));
    Ok((parts, shown))
}

fn u16_param(v: &OwnedValue) -> Option<u16> {
    u16::try_from(v).ok().or_else(|| u32::try_from(v).ok().and_then(|x| u16::try_from(x).ok()))
}

/// obexd's filter dictionary as application parameters.
fn filters(f: &HashMap<String, OwnedValue>, listing: bool) -> Result<Vec<(u8, Vec<u8>)>, Error> {
    let mut out = Vec::new();
    let mut max = u16::MAX;
    for (k, v) in f {
        match k.as_str() {
            "Format" => {
                let s = <&str>::try_from(v).map_err(|_| Error::InvalidArguments("Format".into()))?;
                let b = match s.to_lowercase().as_str() {
                    "vcard21" | "2.1" => 0u8,
                    "vcard30" | "3.0" => 1,
                    _ => return Err(Error::InvalidArguments(format!("Format {s:?}"))),
                };
                if !listing {
                    out.push((tag::FORMAT, vec![b]));
                }
            }
            "Order" => {
                let s = <&str>::try_from(v).map_err(|_| Error::InvalidArguments("Order".into()))?;
                let b = match s {
                    "indexed" => 0u8,
                    "alphanumeric" => 1,
                    "phonetic" => 2,
                    _ => return Err(Error::InvalidArguments(format!("Order {s:?}"))),
                };
                if listing {
                    out.push((tag::ORDER, vec![b]));
                }
            }
            "Offset" => {
                let n = u16_param(v).ok_or(Error::InvalidArguments("Offset".into()))?;
                out.push((tag::LIST_START_OFFSET, n.to_be_bytes().to_vec()));
            }
            "MaxCount" => max = u16_param(v).ok_or(Error::InvalidArguments("MaxCount".into()))?,
            "Fields" => {
                let names: Vec<String> =
                    Vec::<String>::try_from(v.try_clone().map_err(zbus::Error::from)?).map_err(|_| Error::InvalidArguments("Fields".into()))?;
                let mut mask = 0u64;
                for n in names {
                    match FIELDS.iter().position(|f| f.eq_ignore_ascii_case(&n)) {
                        Some(i) => mask |= 1 << i,
                        None => return Err(Error::InvalidArguments(format!("field {n:?}"))),
                    }
                }
                if !listing && mask != 0 {
                    out.push((tag::PROPERTY_SELECTOR, mask.to_be_bytes().to_vec()));
                }
            }
            _ => {}
        }
    }
    out.push((tag::MAX_LIST_COUNT, max.to_be_bytes().to_vec()));
    Ok(out)
}

/// A vCard listing as obexd returns it: (handle, name).
pub fn parse_listing(body: &[u8]) -> Vec<(String, String)> {
    let doc = String::from_utf8_lossy(body);
    xml::elements(&doc, "card")
        .into_iter()
        .filter_map(|mut a| Some((a.remove("handle")?, a.remove("name").unwrap_or_default())))
        .collect()
}

pub struct Phonebook {
    sh: Arc<Shared>,
    session: String,
    client: ClientRef,
    /// Path components of the selected phonebook (Select), and as shown.
    folder: Mutex<Option<(Vec<String>, String)>>,
}

impl Phonebook {
    pub fn new(sh: Arc<Shared>, session: String, client: ClientRef) -> Self {
        Phonebook { sh, session, client, folder: Mutex::new(None) }
    }

    fn selected(&self) -> Result<(Vec<String>, String), Error> {
        self.folder.lock().unwrap().clone().ok_or(Error::Forbidden("Call Select first".into()))
    }

    /// The selected phonebook's object name for PullPhoneBook.
    fn object(&self) -> Result<String, Error> {
        Ok(format!("{}.vcf", self.selected()?.0.join("/")))
    }

    async fn listing(&self, params: Vec<(u8, Vec<u8>)>) -> Result<Vec<(String, String)>, Error> {
        self.selected()?;
        let body = exchange(&self.client, move |c| {
            Box::pin(async move {
                let headers = vec![
                    Header::Name(String::new()),
                    Header::Type("x-bt/vcard-listing".into()),
                    app_params(&params),
                ];
                c.get(headers).await.map(|(b, _)| b)
            })
        })
        .await?;
        Ok(parse_listing(&body))
    }

    async fn fetch(&self, name: String, mime: &'static str, targetfile: &str, params: Vec<(u8, Vec<u8>)>) -> Result<(OwnedObjectPath, HashMap<String, OwnedValue>), Error> {
        let shown = name.clone();
        transfer(
            &self.sh,
            &self.session,
            self.client.clone(),
            &shown,
            targetfile,
            Box::new(move |c| {
                Box::pin(async move {
                    let headers = vec![Header::Name(name), Header::Type(mime.into()), app_params(&params)];
                    c.get(headers).await.map(|(b, _)| b)
                })
            }),
        )
        .await
    }
}

#[interface(name = "org.bluez.obex.PhonebookAccess1")]
impl Phonebook {
    async fn select(&self, location: String, phonebook: String) -> Result<(), Error> {
        let (parts, shown) = folder_for(&location, &phonebook)?;
        let walk = parts.clone();
        exchange(&self.client, move |c| {
            Box::pin(async move {
                c.setpath(Some(""), false).await?;
                for p in &walk {
                    c.setpath(Some(p), false).await?;
                }
                Ok(())
            })
        })
        .await?;
        *self.folder.lock().unwrap() = Some((parts, shown));
        Ok(())
    }

    async fn pull_all(&self, targetfile: String, filters: HashMap<String, OwnedValue>) -> Result<(OwnedObjectPath, HashMap<String, OwnedValue>), Error> {
        let params = self::filters(&filters, false)?;
        self.fetch(self.object()?, "x-bt/phonebook", &targetfile, params).await
    }

    async fn pull(&self, vcard: String, targetfile: String, filters: HashMap<String, OwnedValue>) -> Result<(OwnedObjectPath, HashMap<String, OwnedValue>), Error> {
        self.selected()?;
        let params: Vec<_> = self::filters(&filters, false)?.into_iter().filter(|(t, _)| *t != tag::MAX_LIST_COUNT).collect();
        self.fetch(vcard, "x-bt/vcard", &targetfile, params).await
    }

    async fn list(&self, filters: HashMap<String, OwnedValue>) -> Result<Vec<(String, String)>, Error> {
        self.listing(self::filters(&filters, true)?).await
    }

    async fn search(&self, field: String, value: String, filters: HashMap<String, OwnedValue>) -> Result<Vec<(String, String)>, Error> {
        let attr = match field.to_lowercase().as_str() {
            "name" => 0u8,
            "number" => 1,
            "sound" => 2,
            _ => return Err(Error::InvalidArguments(format!("field {field:?} (name, number, sound)"))),
        };
        let mut params = self::filters(&filters, true)?;
        params.push((tag::SEARCH_ATTRIBUTE, vec![attr]));
        params.push((tag::SEARCH_VALUE, value.into_bytes()));
        self.listing(params).await
    }

    async fn get_size(&self) -> Result<u16, Error> {
        let name = self.object()?;
        let headers = exchange(&self.client, move |c| {
            Box::pin(async move {
                let headers = vec![
                    Header::Name(name),
                    Header::Type("x-bt/phonebook".into()),
                    app_params(&[(tag::MAX_LIST_COUNT, vec![0, 0])]),
                ];
                c.get(headers).await.map(|(_, h)| h)
            })
        })
        .await?;
        let p = parse_app_params(&headers);
        match p.get(&tag::PHONEBOOK_SIZE) {
            Some(v) if v.len() == 2 => Ok(u16::from_be_bytes([v[0], v[1]])),
            _ => Err(Error::Failed("the phone did not report the size".into())),
        }
    }

    fn update_version(&self) -> Result<(), Error> {
        Err(Error::NotSupported("version counters are not supported".into()))
    }

    fn list_filter_fields(&self) -> Vec<String> {
        FIELDS.iter().map(|s| s.to_string()).collect()
    }

    #[zbus(property)]
    fn folder(&self) -> String {
        self.folder.lock().unwrap().as_ref().map(|f| f.1.clone()).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders() {
        assert_eq!(folder_for("int", "pb").unwrap().0, ["telecom", "pb"]);
        assert_eq!(folder_for("sim1", "ich").unwrap().1, "/SIM1/telecom/ich");
        assert!(folder_for("int", "xyz").is_err());
        assert!(folder_for("sim2", "pb").is_err());
    }

    #[test]
    fn filter_params() {
        let f = HashMap::from([
            ("Format".to_string(), OwnedValue::from(zbus::zvariant::Str::from("vcard30"))),
            ("MaxCount".to_string(), OwnedValue::from(10u16)),
            (
                "Fields".to_string(),
                zbus::zvariant::Value::from(vec!["FN".to_string(), "TEL".to_string()]).try_into().unwrap(),
            ),
        ]);
        let p: HashMap<u8, Vec<u8>> = filters(&f, false).unwrap().into_iter().collect();
        assert_eq!(p[&tag::FORMAT], [1]);
        assert_eq!(p[&tag::MAX_LIST_COUNT], [0, 10]);
        assert_eq!(p[&tag::PROPERTY_SELECTOR], (0b1000_0010u64).to_be_bytes());
    }

    #[test]
    fn listing() {
        let l = parse_listing(br#"<vCard-listing version="1.0"><card handle="0.vcf" name="Me"/><card handle="1.vcf" name="Doe;Jane"/></vCard-listing>"#);
        assert_eq!(l, [("0.vcf".to_string(), "Me".to_string()), ("1.vcf".to_string(), "Doe;Jane".to_string())]);
    }
}
