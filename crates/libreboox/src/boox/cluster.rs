//! The cluster definition the companion installs on the tablet, and the enrollment profile around it.
//! Every URL starts with the public base or its `wss` form; the values follow the path table.

use serde_json::{Value, json};

use crate::config::Config;
use crate::settings::Integrations;

/// The tablet's cluster. `uid` is the installation identity (`q_` + hex), `bucket` the object bucket.
pub fn cluster(cfg: &Config, uid: &str, bucket: &str) -> Value {
    let base = cfg.base();
    let wss = format!("{}/replicate", cfg.wss_base());
    let id = format!("libreboox_{}", uid.trim_start_matches("q_").chars().take(16).collect::<String>());
    json!({
        "clusterId": id,
        "lang": id,
        "name": "libreboox",
        "region": "self-hosted",
        "clusterHost": {
            "onyxHostBaseUrl": base,
            "onyxContentHostBaseUrl": base,
            "onyxSend2BooxHostBaseUrl": base,
            "shopBookUrl": format!("{base}/sink/shop"),
            "onyxMaterialHostBaseUrl": format!("{base}/templates/hub"),
            "onyxLogHostBaseUrl": format!("{base}/sink/log"),
            "onyxCloudDataHostBaseUrl": format!("{base}/sink/data"),
            "onyxCouchbaseWSSHost": wss,
            "onyxMessageReplicator": wss,
        },
        "ossConfig": {
            "ossNoteEndPoint": base,
            "ossDeprecatedEndPoint": base,
            "ossAIEndPoint": base,
            "ossLogEndpoint": base,
            "ossTestEndpoint": base,
            "ossNoteBucket": bucket,
            "ossDeprecatedBucket": bucket,
            "ossAIBucket": bucket,
            "ossLogBucket": bucket,
            "ossTestBucket": bucket,
        },
        "couchbase": {"onyxCouchbaseWSSHost": wss},
        "messageCouchbase": {"onyxCouchbaseWSSHost": wss},
    })
}

/// Settings the companion applies besides the cluster.
pub fn settings(cfg: &Config, integ: &Integrations) -> Value {
    let ntp = match &integ.ntp_override {
        Some(host) => vec![host.clone()],
        None => DEFAULT_NTP.map(String::from).to_vec(),
    };
    let captive =
        integ.captive_portal_url.as_ref().map_or_else(|| format!("{}/generate_204", cfg.base()), |u| u.to_string());
    json!({"ntp": ntp, "captivePortal": captive})
}

/// The NTP answer when the owner sets no override.
pub const DEFAULT_NTP: [&str; 3] = ["ptbtime1.ptb.de", "ptbtime2.ptb.de", "ptbtime3.ptb.de"];

/// The enrollment response. `login` is the account name and its code, the latter the account's login secret.
pub fn profile(
    cfg: &Config,
    integ: &Integrations,
    device_id: &str,
    uid: &str,
    bucket: &str,
    companion_token: &str,
    (account, code): (&str, &str),
) -> Value {
    json!({
        "version": 1,
        "deviceId": device_id,
        "nativeUid": uid,
        "companionToken": companion_token,
        "account": {"account": account, "code": code},
        "cluster": cluster(cfg, uid, bucket),
        "settings": settings(cfg, integ),
    })
}
