//! The cluster definition the companion installs on the tablet, and the enrollment profile around it.
//! Every URL starts with the public base or its `wss` form; the values follow the path table.

use serde_json::{Value, json};

use crate::config::Config;

/// The tablet's cluster. `uid` is the installation identity (`q_` + hex), `bucket` the object bucket.
pub fn cluster(cfg: &Config, uid: &str, bucket: &str) -> Value {
    let base = cfg.base();
    let wss = format!("{}/replicate", cfg.wss_base());
    let id = format!("quire_{}", uid.trim_start_matches("q_").chars().take(16).collect::<String>());
    json!({
        "clusterId": id,
        "lang": id,
        "name": "quire",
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
pub fn settings(cfg: &Config) -> Value {
    json!({"ntp": cfg.ntp_hosts, "captivePortal": cfg.captive_portal_url.as_ref().map(url::Url::as_str)})
}

/// The enrollment response. `code` is the account's login secret.
pub fn profile(
    cfg: &Config,
    device_id: &str,
    uid: &str,
    bucket: &str,
    companion_token: &str,
    account: &str,
    code: &str,
) -> Value {
    json!({
        "version": 1,
        "deviceId": device_id,
        "nativeUid": uid,
        "companionToken": companion_token,
        "account": {"account": account, "code": code},
        "cluster": cluster(cfg, uid, bucket),
        "settings": settings(cfg),
    })
}
