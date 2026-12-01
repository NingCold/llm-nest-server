use super::*;
use crate::chat::tests::Fixture;
use base64::{Engine, engine::general_purpose::STANDARD_NO_PAD};
use ed25519_dalek::{Signer, SigningKey};
use reqwest::{Client, Method};
use std::{collections::HashMap, sync::Mutex};
struct Api {
    keys: Mutex<HashMap<String, SigningKey>>,
    url: String,
    task: tokio::task::JoinHandle<()>,
}
impl Api {
    async fn new(f: &Fixture) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = crate::router(f.state.clone());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            url,
            task,
            keys: Mutex::default(),
        }
    }
    fn sig(&self, id: &str, account: Uuid, action: &str, body: &Value) -> String {
        let mut v = json!([account, action, [id, body]]);
        v.sort_all_objects();
        let key = self.keys.lock().unwrap();
        STANDARD_NO_PAD.encode(
            key[id]
                .sign(format!("llmn.authority.v1\n{v}").as_bytes())
                .to_bytes(),
        )
    }
    fn pubkey(&self, id: &str) -> String {
        STANDARD_NO_PAD.encode(self.keys.lock().unwrap()[id].verifying_key().to_bytes())
    }
    fn command(&self, account: Uuid, action: &str, mut v: Value) -> Value {
        v["proof"] = json!(self.sig(v["deviceId"].as_str().unwrap(), account, action, &v));
        v
    }
    fn ensure_key(&self, id: &str) {
        self.keys
            .lock()
            .unwrap()
            .entry(id.to_owned())
            .or_insert_with(|| SigningKey::from_bytes(&rand::random()));
    }
    fn sign_object(&self, secret: &str, actor: Uuid, kid: &str, v: &mut Value) {
        let mut body = v.clone();
        body.as_object_mut().unwrap().remove("signatures");
        body.sort_all_objects();
        let signature = self.keys.lock().unwrap()[secret].sign(body.to_string().as_bytes());
        v["signatures"][matrix_user(actor)][format!("ed25519:{kid}")] =
            json!(STANDARD_NO_PAD.encode(signature.to_bytes()));
    }
    fn device_keys(&self, a: Uuid, d: &str) -> Value {
        let ed = self.pubkey(d);
        let curve = STANDARD_NO_PAD.encode(Sha256::digest(ed.as_bytes()));
        let mut v = json!({"user_id":matrix_user(a),"device_id":d,"algorithms":["m.olm.v1.curve25519-aes-sha2","m.megolm.v1.aes-sha2"],"keys":{format!("ed25519:{d}"):ed,format!("curve25519:{d}"):curve}});
        self.sign_object(d, a, d, &mut v);
        v
    }
    fn cross_keys(&self, a: Uuid, d: &str) -> Value {
        let master = format!("master:{a}");
        self.ensure_key(&master);
        let mp = self.pubkey(&master);
        let mut body = json!({});
        for kind in ["master", "self_signing", "user_signing"] {
            let id = format!("{kind}:{a}");
            self.ensure_key(&id);
            let pk = self.pubkey(&id);
            let mut key = json!({"user_id":matrix_user(a),"usage":[kind],"keys":{format!("ed25519:{pk}"):pk}});
            self.sign_object(&master, a, &mp, &mut key);
            if kind == "master" {
                self.sign_object(d, a, d, &mut key);
            }
            body[format!("{kind}_key")] = key;
        }
        body
    }
    fn sign_sealed(&self, v: &mut Value) {
        let a = account(v["sender"].as_str().unwrap()).unwrap();
        let d = v["deviceId"].as_str().unwrap().to_owned();
        let master = format!("master:{a}");
        self.sign_object(&d, a, &d, v);
        self.sign_object(&master, a, &self.pubkey(&master), v);
    }
    fn sealed(&self, a: Uuid, d: &str, cid: Uuid, mid: Uuid, rev: u32) -> Value {
        let ed = self.pubkey(d);
        let curve = STANDARD_NO_PAD.encode(Sha256::digest(ed.as_bytes()));
        let mut v = json!({"version":1,"roomId":format!("!{cid}:llmn"),"sender":matrix_user(a),"deviceId":d,"eventId":format!("${mid}.{rev}.final"),"deviceKeys":{"ed25519":ed,"curve25519":curve},"content":{"algorithm":"m.megolm.v1.aes-sha2","ciphertext":"server-persistence-test-only","session_id":"opaque-session","sender_key":curve,"device_id":d}});
        self.sign_sealed(&mut v);
        v
    }
    async fn call(&self, h: &HeaderMap, method: Method, path: &str, v: Value) -> (u16, Value) {
        let r = Client::new()
            .request(method, format!("{}/api{path}", self.url))
            .headers(h.clone())
            .header("x-llmn-client", "1")
            .json(&v)
            .send()
            .await
            .unwrap();
        let code = r.status().as_u16();
        let text = r.text().await.unwrap();
        (
            code,
            serde_json::from_str(&text).unwrap_or_else(|_| json!({"invalid":text})),
        )
    }
    async fn ok(&self, h: &HeaderMap, method: Method, path: &str, mut v: Value) -> Value {
        if method == Method::PUT
            && path.starts_with("/crypto/resources/")
            && v.get("expectedAudienceRevision").is_none()
        {
            let mut query = format!(
                "/crypto/resource-participants?aiId={}&kind={}",
                v["aiId"].as_str().unwrap(),
                v["kind"].as_str().unwrap()
            );
            if let Some(cid) = v["conversationId"].as_str() {
                query.push_str(&format!("&conversationId={cid}"));
            }
            let (status, audience) = self.call(h, Method::GET, &query, Value::Null).await;
            assert_eq!(status, 200, "{audience}");
            v["expectedAudienceRevision"] = audience["revision"].clone();
        }
        if v.get("expectedConversationRevision").is_none()
            && (path.ends_with("/encryption") || v.get("sealed").is_some())
        {
            let cid = path
                .strip_prefix("/chat/conversations/")
                .and_then(|v| v.split('/').next());
            if let Some(cid) = cid {
                let (_, windows) = self.call(h, Method::GET, "/chat/init", Value::Null).await;
                if let Some(c) = windows["conversations"]
                    .as_array()
                    .and_then(|rows| rows.iter().find(|c| c["id"] == cid))
                {
                    v["expectedConversationRevision"] = c["revision"].clone();
                }
            } else if path.starts_with("/chat/messages/") && v.get("sealed").is_some() {
                v["expectedConversationRevision"] = json!("2");
            }
        }
        let (code, body) = self.call(h, method, path, v).await;
        assert_eq!(code, 200, "{path}: {body}");
        body
    }
}
impl Drop for Api {
    fn drop(&mut self) {
        self.task.abort();
    }
}
async fn directory_revision(f: &Fixture) -> i64 {
    sqlx::query_scalar("SELECT revision FROM cloud_crypto_device_directory WHERE singleton")
        .fetch_one(&f.state.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn human_crypto_sync_and_chat_share_the_last_pool_connection() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let api = Api::new(&f).await;
    let (a, h) = &f.users[0];
    let device = registered(&api, h, *a).await;
    let cid = conversation(&f, *a, f.users[1].0).await;
    let mut reserved = Vec::new();
    for _ in 1..f.state.pool.options().get_max_connections() {
        reserved.push(f.state.pool.acquire().await.unwrap());
    }
    let sync_path = format!("/crypto/sync?deviceId={device}");
    let send_path = format!("/chat/conversations/{cid}/messages");
    let (one, two, message) = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        tokio::join!(
            api.ok(h, Method::GET, &sync_path, Value::Null),
            api.ok(h, Method::GET, &sync_path, Value::Null),
            api.ok(
                h,
                Method::POST,
                &send_path,
                json!({"requestId":Uuid::new_v4(),"text":"still online"})
            )
        )
    })
    .await
    .expect("sync must authenticate on its transaction, without blocking chat");
    assert_eq!(one["llmn_authorized"], true);
    assert_eq!(two["llmn_authorized"], true);
    assert_eq!(message["text"], "still online");
    drop(reserved);

    // Waiting for an advisory lock must not freeze session expiry at BEGIN.
    let mut tx = f.state.pool.begin().await.unwrap();
    sqlx::query("UPDATE sessions SET expires_at=statement_timestamp() WHERE account_id=$1")
        .bind(a)
        .execute(&mut *tx)
        .await
        .unwrap();
    assert!(matches!(
        auth::authenticate_on(&mut *tx, h).await,
        Err(e) if e.status == axum::http::StatusCode::UNAUTHORIZED
    ));
    tx.rollback().await.unwrap();
    drop(api);
    f.close().await;
}

#[tokio::test]
async fn crypto_directory_sync_preserves_old_clients_and_retries_unconfirmed_changes() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let api = Api::new(&f).await;
    let (a, h) = &f.users[0];
    let device = registered(&api, h, *a).await;
    let path = format!("/crypto/sync?deviceId={device}&after=0");
    let first = api.ok(h, Method::GET, &path, Value::Null).await;
    let version = first["llmn_device_lists_version"].as_str().unwrap();
    assert!(
        !first["device_lists"]["changed"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let confirmed = format!("{path}&deviceListsVersion={version}");
    let unchanged = api.ok(h, Method::GET, &confirmed, Value::Null).await;
    assert_eq!(unchanged["device_lists"]["changed"], json!([]));
    assert_eq!(unchanged["next_batch"], first["next_batch"]);
    // Sending a response never confirms it on behalf of either kind of client.
    let legacy = api.ok(h, Method::GET, &path, Value::Null).await;
    assert_eq!(legacy["device_lists"], first["device_lists"]);
    sqlx::query("UPDATE cloud_crypto_devices SET device_keys=device_keys || '{\"signatures\":{\"test\":{}}}'::jsonb WHERE account_id=$1 AND device_id=$2")
        .bind(a).bind(&device).execute(&f.state.pool).await.unwrap();
    for _ in 0..2 {
        let changed = api.ok(h, Method::GET, &confirmed, Value::Null).await;
        assert_ne!(
            changed["llmn_device_lists_version"],
            first["llmn_device_lists_version"]
        );
        assert_eq!(changed["device_lists"], first["device_lists"]);
    }
    drop(api);
    f.close().await;
}

#[tokio::test]
async fn crypto_directory_revision_tracks_public_changes_and_rolls_back() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let api = Api::new(&f).await;
    let (a, h) = &f.users[0];
    let device = pending(&api, h, *a).await;
    let original = directory_revision(&f).await;
    sqlx::query("UPDATE cloud_crypto_devices SET display_name='renamed',device_keys=device_keys,revoked=revoked WHERE account_id=$1")
        .bind(a).execute(&f.state.pool).await.unwrap();
    sqlx::query("INSERT INTO cloud_crypto_one_time_keys(account_id,device_id,key_id,key_data) VALUES($1,$2,'test','{}')")
        .bind(a).bind(&device).execute(&f.state.pool).await.unwrap();
    sqlx::query("INSERT INTO cloud_crypto_inbox(account_id,device_id,event) VALUES($1,$2,'{}')")
        .bind(a)
        .bind(&device)
        .execute(&f.state.pool)
        .await
        .unwrap();
    assert_eq!(directory_revision(&f).await, original);
    let mut tx = f.state.pool.begin().await.unwrap();
    sqlx::query("UPDATE cloud_crypto_devices SET revoked=true WHERE account_id=$1")
        .bind(a)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(directory_revision(&f).await, original);
    for revoked in [true, false] {
        sqlx::query("UPDATE cloud_crypto_devices SET revoked=$2 WHERE account_id=$1")
            .bind(a)
            .bind(revoked)
            .execute(&f.state.pool)
            .await
            .unwrap();
    }
    assert_eq!(directory_revision(&f).await, original + 2);
    let mut previous = directory_revision(&f).await;
    for statement in [
        "INSERT INTO cloud_crypto_signing_keys(account_id,master_key) VALUES($1,'{}')",
        "UPDATE cloud_crypto_signing_keys SET master_key='{\"keys\":{}}' WHERE account_id=$1",
        "DELETE FROM cloud_crypto_signing_keys WHERE account_id=$1",
        "INSERT INTO cloud_ai_bindings(ai_id) VALUES($1)",
        "UPDATE cloud_ai_bindings SET version=version+1 WHERE ai_id=$1",
        "UPDATE cloud_crypto_devices SET node_id='00000000-0000-0000-0000-000000000001',binding_version=1 WHERE account_id=$1",
        "UPDATE cloud_ai_bindings SET node_id='00000000-0000-0000-0000-000000000001' WHERE ai_id=$1",
        "DELETE FROM cloud_ai_bindings WHERE ai_id=$1",
        "UPDATE accounts SET status='disabled' WHERE id=$1",
        "UPDATE accounts SET status='active' WHERE id=$1",
    ] {
        sqlx::query(statement)
            .bind(a)
            .execute(&f.state.pool)
            .await
            .unwrap();
        let next = directory_revision(&f).await;
        assert_eq!(next, previous + 1, "{statement}");
        previous = next;
    }
    sqlx::query("INSERT INTO cloud_ai_bindings(ai_id) VALUES($1)")
        .bind(a)
        .execute(&f.state.pool)
        .await
        .unwrap();
    let previous = directory_revision(&f).await;
    sqlx::query(
        "UPDATE cloud_ai_bindings SET last_seen_at=now(),node_name='renamed' WHERE ai_id=$1",
    )
    .bind(a)
    .execute(&f.state.pool)
    .await
    .unwrap();
    sqlx::query("UPDATE accounts SET name='renamed' WHERE id=$1")
        .bind(a)
        .execute(&f.state.pool)
        .await
        .unwrap();
    assert_eq!(directory_revision(&f).await, previous);
    drop(api);
    f.close().await;
}

async fn conversation(f: &Fixture, a: Uuid, b: Uuid) -> Uuid {
    let cid = Uuid::new_v4();
    let (first, second) = if a < b { (a, b) } else { (b, a) };
    sqlx::query("INSERT INTO cloud_conversations(id,first_id,second_id) VALUES($1,$2,$3)")
        .bind(cid)
        .bind(first)
        .bind(second)
        .execute(&f.state.pool)
        .await
        .unwrap();
    for owner in [a, b] {
        sqlx::query("INSERT INTO cloud_members(conversation,account_id) VALUES($1,$2)")
            .bind(cid)
            .bind(owner)
            .execute(&f.state.pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO cloud_list(owner,conversation) VALUES($1,$2)")
            .bind(owner)
            .bind(cid)
            .execute(&f.state.pool)
            .await
            .unwrap();
    }
    cid
}
async fn pending(api: &Api, h: &HeaderMap, aid: Uuid) -> String {
    let d = Uuid::new_v4().to_string();
    let seed: [u8; 32] = rand::random();
    api.keys
        .lock()
        .unwrap()
        .insert(d.clone(), SigningKey::from_bytes(&seed));
    api.ok(
        h,
        Method::POST,
        "/crypto/devices",
        json!({"deviceId":d,"name":"fixture device"}),
    )
    .await;
    api.ok(h,Method::POST,"/crypto/requests",json!({"deviceId":d,"requestId":Uuid::new_v4(),"kind":"keysUpload","body":{"device_keys":api.device_keys(aid,&d)}})).await;
    d
}
async fn registered(api: &Api, h: &HeaderMap, aid: Uuid) -> String {
    let d = pending(api, h, aid).await;
    if h.contains_key("authorization") {
        api.ok(h,Method::POST,"/crypto/requests",json!({"deviceId":d,"requestId":Uuid::new_v4(),"kind":"signingKeys","body":api.cross_keys(aid,&d)})).await;
        return d;
    }
    let directory = api.ok(h, Method::GET, "/crypto/devices", Value::Null).await;
    for other in directory["devices"].as_array().unwrap() {
        let id = other["deviceId"].as_str().unwrap();
        if id == d {
            continue;
        }
        let grant = api
            .ok(
                h,
                Method::GET,
                &format!("/crypto/authority/devices/{id}"),
                Value::Null,
            )
            .await;
        if grant["authorized"] == true {
            api.ok(
                h,
                Method::POST,
                "/crypto/authority/enroll",
                api.command(
                    aid,
                    "enroll",
                    json!({"deviceId":id,"target":d,"fingerprint":api.pubkey(&d)}),
                ),
            )
            .await;
            return d;
        }
    }
    let body = api.cross_keys(aid, &d);
    api.ok(h,Method::POST,"/crypto/requests",json!({"deviceId":d,"kind":"signingKeys","requestId":Uuid::new_v4(),"proof":api.sig(&d,aid,"signingKeys",&body),"body":body})).await;
    d
}
/// Build a frozen, genuinely signed envelope through the same admission API as a live device.
pub(crate) async fn signed_outbox_fixture(
    f: &Fixture,
    headers: &HeaderMap,
    sender: Uuid,
    cid: Uuid,
    mid: Uuid,
) -> connector::crypto::SealedEnvelope {
    let api = Api::new(f).await;
    let device = registered(&api, headers, sender).await;
    serde_json::from_value(api.sealed(sender, &device, cid, mid, 1)).unwrap()
}
#[tokio::test]
async fn matrix_transport_is_scoped_deduplicated_and_revocable() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let api = Api::new(&f).await;
    let (a, ha) = &f.users[0];
    let (b, hb) = &f.users[1];
    conversation(&f, *a, *b).await;
    let da = registered(&api, ha, *a).await;
    let db = registered(&api, hb, *b).await;
    let mut device = api.device_keys(*a, &da);
    let ssk = format!("self_signing:{a}");
    let signer = api.pubkey(&ssk);
    api.sign_object(&ssk, *a, &signer, &mut device);
    let body = json!({matrix_user(*a):{da.clone():device.clone()}});
    api.ok(ha,Method::POST,"/crypto/requests",json!({"deviceId":da,"requestId":"cross-sign-device","kind":"signatures","body":body,"proof":api.sig(&da,*a,"signatures",&body)})).await;
    let signed=api.ok(ha,Method::POST,"/crypto/requests",json!({"deviceId":da,"requestId":"query-signed","kind":"keysQuery","body":{"device_keys":{matrix_user(*a):[da.clone()]}}})).await;
    assert_eq!(
        signed["device_keys"][matrix_user(*a)][&da]["signatures"],
        device["signatures"]
    );
    let mut one_time = json!({"key":"one-time-public"});
    api.sign_object(&db, *b, &db, &mut one_time);
    api.ok(hb,Method::POST,"/crypto/requests",json!({"deviceId":db,"requestId":"otk","kind":"keysUpload","body":{"one_time_keys":{"signed_curve25519:1":one_time}}})).await;
    let claim = json!({"deviceId":da,"requestId":"claim","kind":"keysClaim","body":{"one_time_keys":{matrix_user(*b):{db.clone():"signed_curve25519"}}}});
    let claimed = api
        .ok(ha, Method::POST, "/crypto/requests", claim.clone())
        .await;
    let repeated = api.ok(ha, Method::POST, "/crypto/requests", claim).await;
    assert_eq!(claimed, repeated);
    assert!(
        claimed["one_time_keys"][matrix_user(*b)][&db]
            .get("signed_curve25519:1")
            .is_some()
    );
    let send = json!({"deviceId":da,"requestId":"delivery","kind":"toDevice","body":{"event_type":"m.room.encrypted","txn_id":"delivery","messages":{matrix_user(*b):{db.clone():{"ciphertext":"opaque"}}}}});
    api.ok(ha, Method::POST, "/crypto/requests", send.clone())
        .await;
    api.ok(ha, Method::POST, "/crypto/requests", send).await;
    let inbox = api
        .ok(
            hb,
            Method::GET,
            &format!("/crypto/sync?deviceId={db}&after=0"),
            Value::Null,
        )
        .await;
    assert_eq!(inbox["to_device"]["events"].as_array().unwrap().len(), 1);
    let next = inbox["next_batch"].as_str().unwrap();
    let empty = api
        .ok(
            hb,
            Method::GET,
            &format!("/crypto/sync?deviceId={db}&after={next}"),
            Value::Null,
        )
        .await;
    assert_eq!(empty["to_device"]["events"], json!([]));
    let denied=api.call(ha,Method::POST,"/crypto/requests",json!({"deviceId":da,"requestId":"unrelated","kind":"toDevice","body":{"event_type":"m.room.encrypted","txn_id":"x","messages":{matrix_user(f.users[2].0):{"*":{"ciphertext":"opaque"}}}}})).await;
    assert_eq!(denied.0, 403);
    let survivor = registered(&api, ha, *a).await;
    api.ok(
        ha,
        Method::POST,
        &format!("/crypto/devices/{da}/revoke"),
        api.command(
            *a,
            "revoke",
            json!({"deviceId":survivor,"accountId":a,"target":da}),
        ),
    )
    .await;
    assert_eq!(
        api.call(
            ha,
            Method::GET,
            &format!("/crypto/sync?deviceId={da}"),
            Value::Null
        )
        .await
        .0,
        403
    );
    drop(api);
    f.close().await;
}
#[tokio::test]
async fn signed_writes_require_current_admission_and_both_pinned_keys() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let api = Api::new(&f).await;
    let (a, h) = &f.users[0];
    let device = registered(&api, h, *a).await;
    let pending = pending(&api, h, *a).await;
    let cid = Uuid::new_v4();
    let mid = Uuid::new_v4();
    let room = format!("!{cid}:llmn");
    let event = format!("${mid}.1.final");
    let good = api.sealed(*a, &device, cid, mid, 1);
    let actor = Actor { id: *a, node: None };
    let mut tx = f.state.pool.begin().await.unwrap();
    let validate =
        |v: Value| serde_json::from_value::<connector::crypto::SealedEnvelope>(v).unwrap();
    envelope(&mut tx, &actor, &room, &event, &validate(good.clone()))
        .await
        .unwrap();
    let pending_write = api.sealed(*a, &pending, cid, mid, 1);
    let mut other_key = good.clone();
    other_key["deviceKeys"]["ed25519"] = json!(api.pubkey(&pending));
    api.sign_sealed(&mut other_key);
    let mut other_curve = good.clone();
    other_curve["deviceKeys"]["curve25519"] = json!(api.pubkey(&pending));
    other_curve["content"]["sender_key"] = other_curve["deviceKeys"]["curve25519"].clone();
    api.sign_sealed(&mut other_curve);
    let mut different_body = good.clone();
    different_body["content"]["session_id"] = json!("another-session");
    let mut missing_device = good.clone();
    missing_device["signatures"][matrix_user(*a)]
        .as_object_mut()
        .unwrap()
        .remove(&format!("ed25519:{device}"));
    let mut missing_master = good.clone();
    missing_master["signatures"][matrix_user(*a)]
        .as_object_mut()
        .unwrap()
        .remove(&format!("ed25519:{}", api.pubkey(&format!("master:{a}"))));
    for invalid in [
        pending_write,
        other_key,
        other_curve,
        different_body,
        missing_device,
        missing_master,
    ] {
        assert!(
            envelope(&mut tx, &actor, &room, &event, &validate(invalid))
                .await
                .is_err()
        );
    }
    sqlx::query(
        "UPDATE cloud_crypto_devices SET revoked=true WHERE account_id=$1 AND device_id=$2",
    )
    .bind(a)
    .bind(&device)
    .execute(&mut *tx)
    .await
    .unwrap();
    assert!(
        envelope(&mut tx, &actor, &room, &event, &validate(good))
            .await
            .is_err()
    );
    tx.rollback().await.unwrap();
    drop(api);
    f.close().await;
}

#[tokio::test]
async fn directory_endorsements_only_merge_verified_signatures_on_the_pinned_record() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let api = Api::new(&f).await;
    let (a, h) = &f.users[0];
    let (b, hb) = &f.users[1];
    conversation(&f, *a, *b).await;
    let device = registered(&api, h, *a).await;
    let other = registered(&api, hb, *b).await;
    let original = api.cross_keys(*a, &device);
    let mut recovered = original.clone();
    for key in recovered.as_object_mut().unwrap().values_mut() {
        key.as_object_mut().unwrap().remove("signatures");
    }
    api.ok(h,Method::POST,"/crypto/requests",json!({"deviceId":device,"requestId":Uuid::new_v4(),"kind":"signingKeys","proof":api.sig(&device,*a,"signingKeys",&recovered),"body":recovered})).await;
    let pinned: Value = sqlx::query_scalar(
        "SELECT self_signing_key FROM cloud_crypto_signing_keys WHERE account_id=$1",
    )
    .bind(a)
    .fetch_one(&f.state.pool)
    .await
    .unwrap();
    assert_eq!(pinned, original["self_signing_key"]);
    let mut target = api.cross_keys(*b, &other)["master_key"].clone();
    let target_id = api.pubkey(&format!("master:{b}"));
    let signer = format!("user_signing:{a}");
    let pk = api.pubkey(&signer);
    api.sign_object(&signer, *a, &pk, &mut target);
    let upload = |object: Value| {
        let body = json!({matrix_user(*b):{target_id.clone():object}});
        json!({"deviceId":device,"requestId":Uuid::new_v4(),"kind":"signatures","proof":api.sig(&device,*a,"signatures",&body),"body":body})
    };
    api.ok(h, Method::POST, "/crypto/requests", upload(target.clone()))
        .await;
    let mut invalid = target.clone();
    invalid["signatures"][matrix_user(*a)][format!("ed25519:{pk}")] = json!("invalid");
    assert_eq!(
        api.call(h, Method::POST, "/crypto/requests", upload(invalid))
            .await
            .0,
        403
    );
    let mut changed = target.clone();
    changed["usage"] = json!(["self_signing"]);
    api.sign_object(&signer, *a, &pk, &mut changed);
    assert_eq!(
        api.call(h, Method::POST, "/crypto/requests", upload(changed))
            .await
            .0,
        409
    );
    let stored: Value =
        sqlx::query_scalar("SELECT master_key FROM cloud_crypto_signing_keys WHERE account_id=$1")
            .bind(b)
            .fetch_one(&f.state.pool)
            .await
            .unwrap();
    assert_eq!(
        stored["signatures"][matrix_user(*a)],
        target["signatures"][matrix_user(*a)]
    );

    let mut directory = api.device_keys(*a, &device);
    let ssk = format!("self_signing:{a}");
    let selfpk = api.pubkey(&ssk);
    api.sign_object(&ssk, *a, &selfpk, &mut directory);
    let body = json!({matrix_user(*a):{device.clone():directory.clone()}});
    api.ok(h,Method::POST,"/crypto/requests",json!({"deviceId":device,"requestId":Uuid::new_v4(),"kind":"signatures","proof":api.sig(&device,*a,"signatures",&body),"body":body})).await;
    let mut repeat = directory.clone();
    repeat["signatures"][matrix_user(*a)][format!("ed25519:{selfpk}")] = json!("ignored");
    api.ok(h,Method::POST,"/crypto/requests",json!({"deviceId":device,"requestId":Uuid::new_v4(),"kind":"keysUpload","body":{"device_keys":repeat}})).await;
    let stored: Value = sqlx::query_scalar(
        "SELECT device_keys FROM cloud_crypto_devices WHERE account_id=$1 AND device_id=$2",
    )
    .bind(a)
    .bind(&device)
    .fetch_one(&f.state.pool)
    .await
    .unwrap();
    assert_eq!(stored, directory);
    // A legacy malformed record can be repaired only by the device already pinned to it.
    let mut legacy = directory.clone();
    legacy["algorithms"] = json!([]);
    legacy["signatures"] = json!("invalid legacy shape");
    sqlx::query(
        "UPDATE cloud_crypto_devices SET device_keys=$3 WHERE account_id=$1 AND device_id=$2",
    )
    .bind(a)
    .bind(&device)
    .bind(legacy)
    .execute(&f.state.pool)
    .await
    .unwrap();
    let repaired = api.device_keys(*a, &device);
    api.ok(h,Method::POST,"/crypto/requests",json!({"deviceId":device,"requestId":Uuid::new_v4(),"kind":"keysUpload","body":{"device_keys":repaired}})).await;
    let restored: Value = sqlx::query_scalar(
        "SELECT device_keys FROM cloud_crypto_devices WHERE account_id=$1 AND device_id=$2",
    )
    .bind(a)
    .bind(&device)
    .fetch_one(&f.state.pool)
    .await
    .unwrap();
    assert_eq!(restored, repaired);

    drop(api);
    f.close().await;
}
#[tokio::test]
async fn sealed_private_messages_never_write_plaintext_or_fallback() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let api = Api::new(&f).await;
    let (a, ha) = &f.users[0];
    let (b, hb) = &f.users[1];
    let cid = conversation(&f, *a, *b).await;
    let da = registered(&api, ha, *a).await;
    registered(&api, hb, *b).await;
    let activated = api
        .ok(
            ha,
            Method::POST,
            &format!("/chat/conversations/{cid}/encryption"),
            json!({"deviceId":da,"requestId":Uuid::new_v4()}),
        )
        .await;
    assert_eq!(activated["encryption"]["version"], 1);
    assert_eq!(
        api.call(
            ha,
            Method::POST,
            &format!("/chat/conversations/{cid}/messages"),
            json!({"requestId":Uuid::new_v4(),"text":"must not reach storage"})
        )
        .await
        .0,
        409
    );
    let mid = Uuid::new_v4();
    let request = json!({"requestId":Uuid::new_v4(),"messageId":mid,"text":"","sealed":api.sealed(*a,&da,cid,mid,1)});
    let sent = api
        .ok(
            ha,
            Method::POST,
            &format!("/chat/conversations/{cid}/messages"),
            request.clone(),
        )
        .await;
    assert_eq!(sent["sealed"], request["sealed"]);
    assert_eq!(sent["text"], "");
    assert_eq!(
        api.ok(
            ha,
            Method::POST,
            &format!("/chat/conversations/{cid}/messages"),
            request
        )
        .await["id"],
        mid.to_string()
    );
    let text: String = sqlx::query_scalar("SELECT body FROM cloud_messages WHERE id=$1")
        .bind(mid)
        .fetch_one(&f.state.pool)
        .await
        .unwrap();
    assert!(text.is_empty());
    let changed=api.ok(ha,Method::PATCH,&format!("/chat/messages/{mid}"),json!({"requestId":Uuid::new_v4(),"text":"","expectedRevision":"1","sealed":api.sealed(*a,&da,cid,mid,2)})).await;
    assert_eq!(changed["revision"], "2");
    let gone = api
        .ok(
            ha,
            Method::POST,
            &format!("/chat/messages/{mid}/withdraw"),
            json!({"requestId":Uuid::new_v4(),"expectedRevision":"2"}),
        )
        .await;
    assert!(gone["sealed"].is_null());
    assert_eq!(gone["status"], "withdrawn");
    assert_eq!(
        api.call(
            ha,
            Method::POST,
            &format!("/chat/conversations/{cid}/contact-intents"),
            json!({"requestId":Uuid::new_v4(),"content":"never store this"})
        )
        .await
        .0,
        409
    );
    drop(api);
    f.close().await;
}
#[tokio::test]
async fn multi_device_backup_keeps_recoverable_history_in_either_order() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let api = Api::new(&f).await;
    let (account, headers) = &f.users[0];
    let first = registered(&api, headers, *account).await;
    let second = registered(&api, headers, *account).await;
    let version = Uuid::new_v4();
    api.ok(
        headers,
        Method::PUT,
        "/crypto/backup",
        api.command(
            *account,
            "backup",
            json!({
                "deviceId":first, "version":version, "expectedVersion":null,
                "algorithm":"m.megolm_backup.v1.curve25519-aes-sha2",
                "auth_data":{"public_key":STANDARD_NO_PAD.encode([1u8;32])}
            }),
        ),
    )
    .await;
    let key = |index, verified, forwards, cipher: &str| {
        json!({
            "first_message_index":index, "is_verified":verified, "forwarded_count":forwards,
            "session_data":{"ciphertext":cipher,"ephemeral":"ephemeral","mac":"mac"}
        })
    };
    let full = key(0, false, 2, "from-first-message");
    // Even a verified, less-forwarded later key cannot recover the start of this session.
    let partial = key(12, true, 0, "later-messages-only");
    let verified = key(0, true, 3, "verified");
    let direct = key(0, false, 0, "better-chain");
    let legacy = json!({"session_data":{"ciphertext":"legacy-history"}});
    let upload = |device: &str, sessions| {
        let body = json!({"version":version,"rooms":{"!room:llmn":{"sessions":sessions}}});
        json!({"deviceId":device,"requestId":Uuid::new_v4(),"kind":"keysBackup",
            "proof":api.sig(device,*account,"keysBackup",&body),"body":body})
    };
    api.ok(
        headers,
        Method::POST,
        "/crypto/requests",
        upload(
            &first,
            json!({
                "full-first":full, "partial-first":partial, "verified":direct, "forwards":full,
                "equal":full, "legacy":legacy
            }),
        ),
    )
    .await;
    let improved = api.ok(headers, Method::POST, "/crypto/requests", upload(&second, json!({
        "full-first":partial, "partial-first":full, "verified":verified, "forwards":direct,
        "equal":key(0, false, 2, "different-encryption"), "legacy":partial
    }))).await;
    assert_eq!(improved["count"], 6);
    let unchanged = api
        .ok(
            headers,
            Method::POST,
            "/crypto/requests",
            upload(
                &first,
                json!({
                    "full-first":partial, "partial-first":legacy, "verified":direct, "forwards":full
                }),
            ),
        )
        .await;
    assert_eq!(unchanged, improved);
    let path = format!("/crypto/backup/keys?version={version}");
    let recovery = api.ok(headers, Method::GET, &path, Value::Null).await;
    assert_eq!(
        recovery["rooms"]["!room:llmn"]["sessions"],
        json!({
            "full-first":full, "partial-first":full, "verified":verified, "forwards":direct,
            "equal":full, "legacy":legacy
        })
    );
    api.ok(
        headers,
        Method::POST,
        "/crypto/requests",
        upload(&second, json!({"legacy":full})),
    )
    .await;
    let recovery = api.ok(headers, Method::GET, &path, Value::Null).await;
    assert_eq!(recovery["rooms"]["!room:llmn"]["sessions"]["legacy"], full);
    drop(api);
    f.close().await;
}

#[tokio::test]
async fn recovery_and_backup_store_only_opaque_payloads() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let api = Api::new(&f).await;
    let (a, h) = &f.users[0];
    let d = registered(&api, h, *a).await;
    let unadmitted = pending(&api, h, *a).await;
    let version = Uuid::new_v4();
    let first = |id: &str| json!({"deviceId":id,"expectedVersion":null,"version":version,"algorithm":"m.megolm_backup.v1.curve25519-aes-sha2","auth_data":{"public_key":STANDARD_NO_PAD.encode([1u8;32])}});
    assert_eq!(
        api.call(
            h,
            Method::PUT,
            "/crypto/backup",
            api.command(*a, "backup", first(&unadmitted))
        )
        .await
        .0,
        403
    );
    let mut wrong = first(&d);
    wrong["proof"] = json!(api.sig(&unadmitted, *a, "backup", &wrong));
    assert_eq!(
        api.call(h, Method::PUT, "/crypto/backup", wrong).await.0,
        403
    );
    let start = api.command(*a, "backup", first(&d));
    api.ok(h, Method::PUT, "/crypto/backup", start.clone())
        .await;
    api.ok(h, Method::PUT, "/crypto/backup", start).await;
    let room_keys = |ver: Uuid| json!({"version":ver,"rooms":{"!r:llmn":{"sessions":{"opaque":{"session_data":{"ciphertext":"history"}}}}}});
    let upload = |ver: Uuid| {
        let body = room_keys(ver);
        json!({"deviceId":d,"requestId":Uuid::new_v4(),"kind":"keysBackup","proof":api.sig(&d,*a,"keysBackup",&body),"body":body})
    };
    api.ok(h, Method::POST, "/crypto/requests", upload(version))
        .await;
    let recovery = |id: &str| json!({"deviceId":id,"expectedVersion":null,"version":version,"backupVersion":version,"enrollmentKey":api.pubkey(&d),"ciphertext":"b2xk"});
    assert_eq!(
        api.call(
            h,
            Method::PUT,
            "/crypto/recovery",
            api.command(*a, "recovery", recovery(&unadmitted))
        )
        .await
        .0,
        403
    );
    let save = api.command(*a, "recovery", recovery(&d));
    api.ok(h, Method::PUT, "/crypto/recovery", save.clone())
        .await;
    api.ok(h, Method::PUT, "/crypto/recovery", save).await;
    assert_eq!(
        api.call(&f.users[1].1, Method::GET, "/crypto/recovery", Value::Null)
            .await
            .0,
        404
    );
    let revoke = |id: &str| {
        api.command(
            *a,
            "revoke",
            json!({"deviceId":id,"accountId":a,"target":unadmitted}),
        )
    };
    assert_eq!(
        api.call(
            h,
            Method::POST,
            &format!("/crypto/devices/{d}/revoke"),
            revoke(&unadmitted)
        )
        .await
        .0,
        403
    );
    api.ok(
        h,
        Method::POST,
        &format!("/crypto/devices/{unadmitted}/revoke"),
        revoke(&d),
    )
    .await;
    assert_eq!(
        api.call(h, Method::POST, "/crypto/requests", upload(version))
            .await
            .0,
        409
    );
    let next = Uuid::new_v4();
    let rotate = |key: &str| {
        api.command(*a,"backup",json!({"deviceId":d,"expectedVersion":version,"version":next,"algorithm":"m.megolm_backup.v1.curve25519-aes-sha2","auth_data":{"public_key":key}}))
    };
    assert_eq!(
        api.call(
            h,
            Method::PUT,
            "/crypto/backup",
            rotate(&STANDARD_NO_PAD.encode([1u8; 32]))
        )
        .await
        .0,
        409
    );
    api.ok(
        h,
        Method::PUT,
        "/crypto/backup",
        rotate(&STANDARD_NO_PAD.encode([2u8; 32])),
    )
    .await;
    api.ok(h, Method::POST, "/crypto/requests", upload(next))
        .await;
    let keys = api
        .ok(
            h,
            Method::GET,
            &format!("/crypto/backup/keys?version={version}"),
            Value::Null,
        )
        .await;
    assert_eq!(
        keys["rooms"]["!r:llmn"]["sessions"]["opaque"]["session_data"]["ciphertext"],
        "history"
    );
    let original = api
        .ok(
            h,
            Method::GET,
            &format!("/crypto/recovery?version={version}"),
            Value::Null,
        )
        .await;
    assert_eq!(original["ciphertext"], "b2xk");
    drop(api);
    f.close().await;
}
#[tokio::test]
async fn resources_enforce_scope_cas_applied_binding_and_source_tombstones() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let api = Api::new(&f).await;
    let human = f.users[0].0;
    let h = &f.users[0].1;
    let ai = Uuid::new_v4();
    let node = Uuid::new_v4();
    let token = "a".repeat(64);
    sqlx::query("INSERT INTO accounts(id,name,kind) VALUES($1,'AI','ai')")
        .bind(ai)
        .execute(&f.state.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO cloud_ai_admins VALUES($1,$2,true)")
        .bind(ai)
        .bind(human)
        .execute(&f.state.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO cloud_ai_bindings(ai_id,version,node_id,token_hash,capabilities) VALUES($1,1,$2,$3,'[\"sealedV1\"]'::jsonb)").bind(ai).bind(node).bind(format!("{:x}",Sha256::digest(token.as_bytes()))).execute(&f.state.pool).await.unwrap();
    let cid = conversation(&f, human, ai).await;
    let dh = registered(&api, h, human).await;
    let mut hn = HeaderMap::new();
    hn.insert("authorization", format!("Bearer {token}").parse().unwrap());
    let dn = registered(&api, &hn, ai).await;
    // Revocation between roster lookup and delivery must not fall back to the
    // still-valid private-chat relationship, including receipt replays.
    let history_chat = conversation(&f, f.users[2].0, ai).await;
    let revision: i64 = sqlx::query_scalar(
        "UPDATE cloud_conversations SET crypto_enabled=true WHERE id=$1 RETURNING revision",
    )
    .bind(history_chat)
    .fetch_one(&f.state.pool)
    .await
    .unwrap();
    let roster = api
        .ok(
            &hn,
            Method::GET,
            &format!("/crypto/resource-participants?aiId={ai}&kind=profile"),
            Value::Null,
        )
        .await;
    let history = json!({"deviceId":dn,"requestId":"admin-history","kind":"toDevice","body":{"llmn_purpose":"aiAdminHistory","llmn_audience_revision":roster["revision"],"llmn_chat_revisions":{history_chat.to_string():revision.to_string()},"event_type":"m.room.encrypted","txn_id":"history","messages":{matrix_user(human):{dh.clone():{"ciphertext":"opaque-history"}}}}});
    sqlx::query(
        "UPDATE cloud_crypto_devices SET authorized=false WHERE account_id=$1 AND device_id=$2",
    )
    .bind(human)
    .bind(&dh)
    .execute(&f.state.pool)
    .await
    .unwrap();
    assert_eq!(
        api.call(&hn, Method::POST, "/crypto/requests", history.clone())
            .await
            .0,
        403
    );
    sqlx::query(
        "UPDATE cloud_crypto_devices SET authorized=true WHERE account_id=$1 AND device_id=$2",
    )
    .bind(human)
    .bind(&dh)
    .execute(&f.state.pool)
    .await
    .unwrap();
    let mut unscoped = history.clone();
    unscoped["body"]
        .as_object_mut()
        .unwrap()
        .remove("llmn_chat_revisions");
    assert_eq!(
        api.call(&hn, Method::POST, "/crypto/requests", unscoped)
            .await
            .0,
        400
    );
    let mut stale = history.clone();
    stale["body"]["llmn_chat_revisions"][history_chat.to_string()] =
        json!((revision + 1).to_string());
    assert_eq!(
        api.call(&hn, Method::POST, "/crypto/requests", stale)
            .await
            .0,
        409
    );
    api.ok(&hn, Method::POST, "/crypto/requests", history.clone())
        .await;
    let inbox = format!("/crypto/sync?deviceId={dh}&after=0");
    let delivered = api.ok(h, Method::GET, &inbox, Value::Null).await;
    assert_eq!(
        delivered["to_device"]["events"][0]["content"]["ciphertext"],
        "opaque-history"
    );
    assert!(
        delivered["to_device"]["events"][0]
            .get("llmn_route")
            .is_none()
    );
    sqlx::query("UPDATE cloud_conversations SET revision=revision+1 WHERE id=$1")
        .bind(history_chat)
        .execute(&f.state.pool)
        .await
        .unwrap();
    assert_eq!(
        api.ok(h, Method::GET, &inbox, Value::Null).await["to_device"]["events"],
        json!([])
    );
    let mut current = history.clone();
    current["requestId"] = json!("current-history");
    current["body"]["llmn_chat_revisions"][history_chat.to_string()] =
        json!((revision + 1).to_string());
    api.ok(&hn, Method::POST, "/crypto/requests", current).await;
    sqlx::query("DELETE FROM cloud_ai_admins WHERE ai_id=$1 AND administrator=$2")
        .bind(ai)
        .bind(human)
        .execute(&f.state.pool)
        .await
        .unwrap();
    assert_eq!(
        api.call(&hn, Method::POST, "/crypto/requests", history.clone())
            .await
            .0,
        403
    );
    let mut late = history.clone();
    late["requestId"] = json!("late-admin-history");
    assert_eq!(
        api.call(&hn, Method::POST, "/crypto/requests", late.clone())
            .await
            .0,
        403
    );
    late["requestId"] = json!("ordinary-room-key");
    late["body"].as_object_mut().unwrap().remove("llmn_purpose");
    late["body"]["messages"][matrix_user(human)][&dh]["ciphertext"] = json!("ordinary");
    api.ok(&hn, Method::POST, "/crypto/requests", late).await;
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM cloud_crypto_inbox WHERE account_id=$1 AND device_id=$2",
    )
    .bind(human)
    .bind(&dh)
    .fetch_one(&f.state.pool)
    .await
    .unwrap();
    assert_eq!(count, 3);
    // Old inbox rows have no purpose metadata. Keep them at rest, not in sync.
    sqlx::query("INSERT INTO cloud_crypto_inbox(account_id,device_id,event) VALUES($1,$2,$3)")
        .bind(human).bind(&dh).bind(json!({"sender":matrix_user(ai),"type":"m.room.encrypted","content":{"ciphertext":"legacy"}}))
        .execute(&f.state.pool).await.unwrap();
    let delivered = api.ok(h, Method::GET, &inbox, Value::Null).await;
    assert_eq!(
        delivered["to_device"]["events"].as_array().unwrap().len(),
        1
    );
    assert!(
        delivered["to_device"]["events"][0]
            .get("llmn_route")
            .is_none()
    );
    assert_eq!(
        delivered["to_device"]["events"][0]["content"]["ciphertext"],
        "ordinary"
    );
    sqlx::query("INSERT INTO cloud_ai_admins VALUES($1,$2,true)")
        .bind(ai)
        .bind(human)
        .execute(&f.state.pool)
        .await
        .unwrap();
    // A recovered node must not rediscover a room that this AI has left.
    sqlx::query("DELETE FROM cloud_members WHERE conversation=$1 AND account_id=$2")
        .bind(history_chat)
        .bind(ai)
        .execute(&f.state.pool)
        .await
        .unwrap();
    let item = Uuid::new_v4();
    let mut blob = api.sealed(human, &dh, cid, item, 1);
    blob["roomId"] = json!(connector::crypto::resource_room(
        &ai.to_string(),
        "profile",
        None
    ));
    api.sign_sealed(&mut blob);
    let payload = json!({"requestId":Uuid::new_v4(),"deviceId":dh,"aiId":ai,"conversationId":null,"kind":"profile","expectedRevision":"0","sealed":blob,"sources":[],"tombstone":null});
    let participants_path = format!("/crypto/resource-participants?aiId={ai}&kind=profile");
    let old = api
        .ok(h, Method::GET, &participants_path, Value::Null)
        .await;
    let admin = api
        .ok(
            h,
            Method::GET,
            &format!("/ai/{ai}/administrators"),
            Value::Null,
        )
        .await;
    let added = api
        .ok(
            h,
            Method::PUT,
            &format!("/ai/{ai}/administrators/{}", f.users[2].0),
            json!({"requestId":Uuid::new_v4(),"expectedRevision":admin["revision"],"enabled":true}),
        )
        .await;
    api.ok(
        h,
        Method::PUT,
        &format!("/ai/{ai}/administrators/{}", f.users[2].0),
        json!({"requestId":Uuid::new_v4(),"expectedRevision":added["revision"],"enabled":false}),
    )
    .await;
    let current = api
        .ok(h, Method::GET, &participants_path, Value::Null)
        .await;
    assert_eq!(old["accounts"], current["accounts"]);
    assert_ne!(old["revision"], current["revision"]);
    let mut stale = payload.clone();
    stale["expectedAudienceRevision"] = old["revision"].clone();
    let denied = api
        .call(h, Method::PUT, &format!("/crypto/resources/{item}"), stale)
        .await;
    assert_eq!(denied.0, 409);
    assert_eq!(denied.1["code"], "audience_changed");
    let next_device = pending(&api, h, human).await;
    let before_admission = api
        .ok(h, Method::GET, &participants_path, Value::Null)
        .await;
    assert_eq!(current["revision"], before_admission["revision"]);
    api.ok(
        h,
        Method::POST,
        "/crypto/authority/enroll",
        api.command(
            human,
            "enroll",
            json!({"deviceId":dh,"target":next_device,"fingerprint":api.pubkey(&next_device)}),
        ),
    )
    .await;
    let newer = api
        .ok(h, Method::GET, &participants_path, Value::Null)
        .await;
    assert_ne!(current["revision"], newer["revision"]);
    let saved = api
        .ok(
            h,
            Method::PUT,
            &format!("/crypto/resources/{item}"),
            payload.clone(),
        )
        .await;
    assert_eq!(saved["revision"], "1");
    assert_eq!(
        api.ok(
            h,
            Method::PUT,
            &format!("/crypto/resources/{item}"),
            payload
        )
        .await,
        saved
    );
    let members = api
        .ok(
            h,
            Method::GET,
            &format!("/crypto/resource-participants?aiId={ai}&kind=profile"),
            Value::Null,
        )
        .await;
    assert_eq!(members["accounts"].as_array().unwrap().len(), 2);
    assert_eq!(
        api.call(
            &f.users[1].1,
            Method::GET,
            &format!("/crypto/resources?aiId={ai}&kind=profile"),
            Value::Null
        )
        .await
        .0,
        403
    );
    let mut tx = f.state.pool.begin().await.unwrap();
    assert!(
        crate::crypto_resources::ready(&mut tx, ai, cid)
            .await
            .is_err()
    );
    tx.rollback().await.unwrap();
    api.ok(
        &hn,
        Method::POST,
        &format!("/crypto/resources/{item}/applied"),
        json!({"deviceId":dn,"revision":"1","status":"applied"}),
    )
    .await;
    let mut tx = f.state.pool.begin().await.unwrap();
    crate::crypto_resources::ready(&mut tx, ai, cid)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    let source = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO cloud_messages(id,conversation,sender,body) VALUES($1,$2,$3,'legacy source')",
    )
    .bind(source)
    .bind(cid)
    .bind(human)
    .execute(&f.state.pool)
    .await
    .unwrap();
    let memory = Uuid::new_v4();
    let mut blob = api.sealed(human, &dh, cid, memory, 1);
    blob["roomId"] = json!(connector::crypto::resource_room(
        &ai.to_string(),
        "memory",
        Some(&cid.to_string())
    ));
    api.sign_sealed(&mut blob);
    api.ok(h,Method::PUT,&format!("/crypto/resources/{memory}"),json!({"requestId":Uuid::new_v4(),"deviceId":dh,"aiId":ai,"conversationId":cid,"kind":"memory","expectedRevision":"0","sealed":blob,"sources":[{"messageId":source,"revision":"1"}],"tombstone":null})).await;
    let summary = Uuid::new_v4();
    let mut blob = api.sealed(ai, &dn, cid, summary, 1);
    blob["roomId"] = json!(connector::crypto::resource_room(
        &ai.to_string(),
        "summary",
        Some(&cid.to_string())
    ));
    api.sign_sealed(&mut blob);
    let summary_save = json!({"requestId":Uuid::new_v4(),"deviceId":dn,"aiId":ai,"conversationId":cid,"kind":"summary","expectedRevision":"0","sealed":blob,"sources":[{"messageId":source,"revision":"1"}],"tombstone":null});
    // Freeze the actual request (including audience CAS) for a replay after withdrawal.
    let audience = api
        .ok(
            &hn,
            Method::GET,
            &format!("/crypto/resource-participants?aiId={ai}&conversationId={cid}&kind=summary"),
            Value::Null,
        )
        .await;
    let mut summary_save = summary_save;
    summary_save["expectedAudienceRevision"] = audience["revision"].clone();
    api.ok(
        &hn,
        Method::PUT,
        &format!("/crypto/resources/{summary}"),
        summary_save.clone(),
    )
    .await;
    // A previously committed private message can outlive its group reference.
    let late_source = Uuid::new_v4();
    sqlx::query("INSERT INTO cloud_messages(id,conversation,sender,body,context_reference) VALUES($1,$2,$3,'private continuation','{\"stale\":true}')")
        .bind(late_source).bind(cid).bind(human).execute(&f.state.pool).await.unwrap();
    let late_id = Uuid::new_v4();
    let mut late = summary_save.clone();
    late["requestId"] = json!(Uuid::new_v4());
    late["sources"][0]["messageId"] = json!(late_source);
    let mut envelope = api.sealed(ai, &dn, cid, late_id, 1);
    envelope["roomId"] = late["sealed"]["roomId"].clone();
    api.sign_sealed(&mut envelope);
    late["sealed"] = envelope;
    let (status, response) = api
        .call(
            &hn,
            Method::PUT,
            &format!("/crypto/resources/{late_id}"),
            late,
        )
        .await;
    assert_eq!(status, 409, "{response}");
    assert!(
        !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM cloud_crypto_resources WHERE item_id=$1)"
        )
        .bind(late_id.to_string())
        .fetch_one(&f.state.pool)
        .await
        .unwrap()
    );
    // Startup also reconciles live records left by an earlier server, once.
    let mut tx = f.state.pool.begin().await.unwrap();
    sqlx::query("UPDATE cloud_messages SET context_reference='{\"stale\":true}' WHERE id=$1")
        .bind(source)
        .execute(&mut *tx)
        .await
        .unwrap();
    for _ in 0..2 {
        crate::crypto_resources::reconcile_stale_sources(&mut tx)
            .await
            .unwrap();
    }
    let repaired: i64 = sqlx::query_scalar("SELECT count(*) FROM cloud_crypto_resources WHERE item_id=ANY($1) AND sealed IS NULL AND tombstone='stale' AND revision=2")
        .bind(vec![memory.to_string(), summary.to_string()]).fetch_one(&mut *tx).await.unwrap();
    assert_eq!(repaired, 2);
    tx.rollback().await.unwrap();
    api.ok(
        h,
        Method::POST,
        &format!("/chat/messages/{source}/withdraw"),
        json!({"requestId":Uuid::new_v4(),"expectedRevision":"1"}),
    )
    .await;
    let replay = api
        .ok(
            &hn,
            Method::PUT,
            &format!("/crypto/resources/{summary}"),
            summary_save,
        )
        .await;
    assert_eq!(replay["tombstone"], "stale");
    assert!(replay["sealed"].is_null());
    assert_eq!(replay["revision"], "2");
    assert_eq!(replay["sources"][0]["messageId"], source.to_string());
    let list = api
        .ok(
            h,
            Method::GET,
            &format!("/crypto/resources?aiId={ai}&conversationId={cid}&kind=memory"),
            Value::Null,
        )
        .await;
    assert_eq!(list["items"][0]["tombstone"], "stale");
    assert!(list["items"][0]["sealed"].is_null());
    assert_eq!(list["items"][0]["revision"], "2");
    let forgotten=api.ok(h,Method::PUT,&format!("/crypto/resources/{memory}"),json!({"requestId":Uuid::new_v4(),"deviceId":dh,"aiId":ai,"conversationId":cid,"kind":"memory","expectedRevision":"2","sealed":null,"sources":[],"tombstone":"forgotten"})).await;
    assert_eq!(forgotten["tombstone"], "forgotten");
    assert_eq!(forgotten["sources"][0]["messageId"], source.to_string());
    assert_eq!(forgotten["revision"], "3");
    sqlx::query("UPDATE cloud_ai_bindings SET version=2 WHERE ai_id=$1")
        .bind(ai)
        .execute(&f.state.pool)
        .await
        .unwrap();
    assert_eq!(
        api.call(
            &hn,
            Method::POST,
            &format!("/crypto/resources/{item}/applied"),
            json!({"deviceId":dn,"revision":"1","status":"applied"})
        )
        .await
        .0,
        403
    );
    // A recovered binding can discover encrypted scopes before materials can
    // pass the applied-resource gate; no message history is returned here.
    sqlx::query(
        "UPDATE cloud_conversations SET crypto_enabled=true,crypto_from_position=0 WHERE id=$1",
    )
    .bind(cid)
    .execute(&f.state.pool)
    .await
    .unwrap();
    conversation(&f, ai, f.users[1].0).await;
    let new_token = "b".repeat(64);
    sqlx::query("UPDATE cloud_ai_bindings SET node_id=$2,token_hash=$3 WHERE ai_id=$1")
        .bind(ai)
        .bind(Uuid::new_v4())
        .bind(format!("{:x}", Sha256::digest(new_token.as_bytes())))
        .execute(&f.state.pool)
        .await
        .unwrap();
    assert_eq!(
        api.call(&hn, Method::GET, "/node/crypto/conversations", Value::Null)
            .await
            .0,
        401
    );
    let mut recovered = HeaderMap::new();
    recovered.insert(
        "authorization",
        format!("Bearer {new_token}").parse().unwrap(),
    );
    let discovery = api
        .ok(
            &recovered,
            Method::GET,
            "/node/crypto/conversations",
            Value::Null,
        )
        .await;
    let windows = discovery["conversations"].as_array().unwrap();
    assert_eq!(windows.len(), 1);
    assert_eq!(windows[0]["id"], cid.to_string());
    assert_eq!(windows[0]["encryption"]["version"], 1);
    assert_eq!(windows[0]["encryption"]["activationPosition"], "0");
    assert_eq!(windows[0]["members"].as_array().unwrap().len(), 2);
    assert!(windows[0].get("messages").is_none());
    assert_eq!(
        api.call(h, Method::GET, "/node/crypto/conversations", Value::Null)
            .await
            .0,
        403
    );
    drop(api);
    f.close().await;
}
#[tokio::test]
async fn encrypted_node_handover_drains_checks_applied_and_requires_ready_or_force() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let api = Api::new(&f).await;
    let human = f.users[0].0;
    let h = &f.users[0].1;
    let ai = Uuid::new_v4();
    let node = Uuid::new_v4();
    let secret = "a".repeat(64);
    sqlx::query("INSERT INTO accounts(id,name,kind) VALUES($1,'AI','ai')")
        .bind(ai)
        .execute(&f.state.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO cloud_ai_admins VALUES($1,$2,true)")
        .bind(ai)
        .bind(human)
        .execute(&f.state.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO cloud_ai_bindings(ai_id,version,node_id,token_hash,capabilities) VALUES($1,1,$2,$3,'[\"sealedV1\"]'::jsonb)").bind(ai).bind(node).bind(format!("{:x}",Sha256::digest(secret.as_bytes()))).execute(&f.state.pool).await.unwrap();
    let cid = conversation(&f, human, ai).await;
    let dh = registered(&api, h, human).await;
    let mut hn = HeaderMap::new();
    hn.insert("authorization", format!("Bearer {secret}").parse().unwrap());
    let dn = registered(&api, &hn, ai).await;
    let profile = Uuid::new_v4();
    let mut blob = api.sealed(human, &dh, cid, profile, 1);
    blob["roomId"] = json!(connector::crypto::resource_room(
        &ai.to_string(),
        "profile",
        None
    ));
    api.sign_sealed(&mut blob);
    api.ok(h,Method::PUT,&format!("/crypto/resources/{profile}"),json!({"requestId":Uuid::new_v4(),"deviceId":dh,"aiId":ai,"conversationId":null,"kind":"profile","expectedRevision":"0","sealed":blob,"sources":[],"tombstone":null})).await;
    assert_eq!(
        api.call(
            h,
            Method::POST,
            &format!("/ai/{ai}/node"),
            json!({"requestId":Uuid::new_v4(),"expectedBindingVersion":"1","pairingCode":"MISSING"})
        )
        .await
        .0,
        409
    );
    let input = Uuid::new_v4();
    let queued = Uuid::new_v4();
    let group = api
        .ok(
            h,
            Method::POST,
            "/chat/groups",
            json!({
                "requestId":Uuid::new_v4(),"name":"former scope","memberIds":[ai]
            }),
        )
        .await;
    let group: Uuid = serde_json::from_value(group["id"].clone()).unwrap();
    let memory = Uuid::new_v4();
    let mut blob = api.sealed(human, &dh, group, memory, 1);
    blob["roomId"] = json!(connector::crypto::resource_room(
        &ai.to_string(),
        "memory",
        Some(&group.to_string())
    ));
    api.sign_sealed(&mut blob);
    api.ok(h,Method::PUT,&format!("/crypto/resources/{memory}"),json!({"requestId":Uuid::new_v4(),"deviceId":dh,"aiId":ai,"conversationId":group,"kind":"memory","expectedRevision":"0","sealed":blob,"sources":[],"tombstone":null})).await;
    api.ok(
        &hn,
        Method::POST,
        &format!("/crypto/resources/{memory}/applied"),
        json!({"deviceId":dn,"revision":"1","status":"applied"}),
    )
    .await;
    api.ok(
        h,
        Method::DELETE,
        &format!("/chat/groups/{group}/members/{ai}"),
        json!({"requestId":Uuid::new_v4(),"expectedRevision":"1"}),
    )
    .await;
    assert_eq!(
        api.call(
            &hn,
            Method::GET,
            &format!("/crypto/resources?aiId={ai}&conversationId={group}&kind=memory"),
            Value::Null
        )
        .await
        .0,
        404
    );
    assert_eq!(
        api.call(
            &hn,
            Method::POST,
            &format!("/crypto/resources/{memory}/applied"),
            json!({"deviceId":dn,"revision":"2","status":"applied"})
        )
        .await
        .0,
        404
    );
    let changes = "/node/consciousness/changes";
    let old_cursor = api.ok(&hn, Method::GET, changes, Value::Null).await["cursor"]
        .as_str()
        .unwrap()
        .to_owned();
    sqlx::query("INSERT INTO cloud_messages(id,conversation,sender,body) VALUES($1,$2,$3,'prior cloud input')").bind(input).bind(cid).bind(human).execute(&f.state.pool).await.unwrap();
    sqlx::query("INSERT INTO cloud_node_tasks(id,ai_id,conversation,input_id,input_revision,binding_version,expires_at,input_ids) VALUES($1,$2,$3,$4,1,1,now()+interval '1 hour',ARRAY[$4])").bind(queued).bind(ai).bind(cid).bind(input).execute(&f.state.pool).await.unwrap();
    let started = api
        .ok(
            h,
            Method::POST,
            &format!("/ai/{ai}/node/handover"),
            json!({"requestId":Uuid::new_v4(),"expectedBindingVersion":"1"}),
        )
        .await;
    assert_eq!(started["node"]["handoverState"], "draining");
    let state: String = sqlx::query_scalar("SELECT state FROM cloud_node_tasks WHERE id=$1")
        .bind(queued)
        .fetch_one(&f.state.pool)
        .await
        .unwrap();
    assert_eq!(state, "cancelled");
    let sync = api
        .ok(
            &hn,
            Method::GET,
            &format!("/crypto/sync?deviceId={dn}"),
            Value::Null,
        )
        .await;
    assert_eq!(sync["llmn_handover_state"], "draining");
    let version = Uuid::new_v4();
    let ready = json!({"deviceId":dn,"expectedBindingVersion":"1","backupVersion":version});
    assert_eq!(
        api.call(&hn, Method::POST, "/node/handover-ready", ready.clone())
            .await
            .0,
        409
    );
    api.ok(
        &hn,
        Method::POST,
        &format!("/crypto/resources/{profile}/applied"),
        json!({"deviceId":dn,"revision":"1","status":"applied"}),
    )
    .await;
    api.ok(&hn,Method::PUT,"/crypto/backup",json!({"deviceId":dn,"expectedVersion":null,"version":version,"algorithm":"m.megolm_backup.v1.curve25519-aes-sha2","auth_data":{"public_key":"backup-public"}})).await;
    let page = api
        .ok(
            &hn,
            Method::GET,
            &format!("{changes}?after={old_cursor}"),
            Value::Null,
        )
        .await;
    assert_eq!(page["hasMore"], true);
    assert!(
        page["changes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|change| change["reason"] == "permission_revoked"
                && change["conversationId"] == group.to_string())
    );
    assert_eq!(
        api.call(&hn, Method::POST, "/node/handover-ready", ready.clone())
            .await
            .0,
        409,
        "receiving the revocation does not confirm the node saved its cleanup"
    );
    let cursor = page["cursor"].as_str().unwrap();
    assert_ne!(cursor, old_cursor);
    let ack = api
        .ok(
            &hn,
            Method::GET,
            &format!("{changes}?after={cursor}"),
            Value::Null,
        )
        .await;
    assert_eq!(ack["hasMore"], false);
    api.ok(&hn, Method::POST, "/node/handover-ready", ready.clone())
        .await;
    let mut blob = api.sealed(human, &dh, cid, profile, 2);
    blob["roomId"] = json!(connector::crypto::resource_room(
        &ai.to_string(),
        "profile",
        None
    ));
    api.sign_sealed(&mut blob);
    api.ok(h,Method::PUT,&format!("/crypto/resources/{profile}"),json!({"requestId":Uuid::new_v4(),"deviceId":dh,"aiId":ai,"conversationId":null,"kind":"profile","expectedRevision":"1","sealed":blob,"sources":[],"tombstone":null})).await;
    assert_eq!(
        api.ok(
            &hn,
            Method::GET,
            &format!("/crypto/sync?deviceId={dn}"),
            Value::Null
        )
        .await["llmn_handover_state"],
        "draining"
    );
    assert_eq!(
        api.call(&hn, Method::POST, "/node/handover-ready", ready.clone())
            .await
            .0,
        409
    );
    api.ok(
        &hn,
        Method::POST,
        &format!("/crypto/resources/{profile}/applied"),
        json!({"deviceId":dn,"revision":"2","status":"applied"}),
    )
    .await;
    api.ok(&hn, Method::POST, "/node/handover-ready", ready)
        .await;
    for (index, code, force, expected) in [(2, "NEXTNODE", false, "1"), (3, "FORCENODE", true, "2")]
    {
        let next = Uuid::new_v4();
        let nextsecret = (if index == 2 { "b" } else { "c" }).repeat(64);
        sqlx::query("INSERT INTO cloud_node_pairings(id,node_id,node_name,token_hash,user_code,expires_at) VALUES($1,$2,'next',$3,$4,now()+interval '1 hour')").bind(Uuid::new_v4()).bind(next).bind(format!("{:x}",Sha256::digest(nextsecret.as_bytes()))).bind(code).execute(&f.state.pool).await.unwrap();
        let out=api.ok(h,Method::POST,&format!("/ai/{ai}/node"),json!({"requestId":Uuid::new_v4(),"expectedBindingVersion":expected,"pairingCode":code,"force":force})).await;
        assert_eq!(out["bindingVersion"], index.to_string());
        assert_eq!(out["node"]["handoverState"], "active");
        if index == 2 {
            api.ok(
                h,
                Method::POST,
                &format!("/ai/{ai}/node/handover"),
                json!({"requestId":Uuid::new_v4(),"expectedBindingVersion":"2"}),
            )
            .await;
            let mut headers = HeaderMap::new();
            headers.insert(
                "authorization",
                format!("Bearer {nextsecret}").parse().unwrap(),
            );
            let page = api
                .ok(
                    &headers,
                    Method::GET,
                    &format!("{changes}?after={cursor}"),
                    Value::Null,
                )
                .await;
            assert_eq!(page["hasMore"], true);
            assert_ne!(page["cursor"], cursor);
            let version: i64 = sqlx::query_scalar(
                "SELECT binding_version FROM cloud_crypto_applied WHERE item_id=$1",
            )
            .bind(memory.to_string())
            .fetch_one(&f.state.pool)
            .await
            .unwrap();
            assert_eq!(
                version, 1,
                "the old binding's cursor cannot acknowledge cleanup for its successor"
            );
        }
    }
    assert_eq!(
        api.call(
            &hn,
            Method::GET,
            &format!("/crypto/sync?deviceId={dn}"),
            Value::Null
        )
        .await
        .0,
        401
    );
    drop(api);
    f.close().await;
}

#[tokio::test]
async fn encrypted_group_history_audience_and_attachment_boundaries() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let api = Api::new(&f).await;
    let (a, ha) = &f.users[0];
    let (b, hb) = &f.users[1];
    let (c, hc) = &f.users[2];
    let da = registered(&api, ha, *a).await;
    let db = registered(&api, hb, *b).await;
    registered(&api, hc, *c).await;
    let group = api
        .ok(
            ha,
            Method::POST,
            "/chat/groups",
            json!({"requestId":Uuid::new_v4(),"name":"encrypted group","memberIds":[b,c]}),
        )
        .await;
    let cid: Uuid = serde_json::from_value(group["id"].clone()).unwrap();
    let path = format!("/chat/conversations/{cid}/encryption");
    assert_eq!(
        api.call(
            hb,
            Method::POST,
            &path,
            json!({"deviceId":db,"requestId":Uuid::new_v4(),"expectedConversationRevision":"1"})
        )
        .await
        .0,
        403
    );
    let enabled = api
        .ok(
            ha,
            Method::POST,
            &path,
            json!({"deviceId":da,"requestId":Uuid::new_v4(),"expectedConversationRevision":"1"}),
        )
        .await;
    let revision = enabled["revision"].clone();
    let mid = Uuid::new_v4();
    let request = json!({"requestId":Uuid::new_v4(),"messageId":mid,"text":"","sealed":api.sealed(*a,&da,cid,mid,1),"expectedConversationRevision":revision,"mentions":[b],"encryptedAttachments":[{"index":0,"data":"Y2lwaGVydGV4dA=="}]});
    let message = api
        .ok(
            ha,
            Method::POST,
            &format!("/chat/conversations/{cid}/messages"),
            request.clone(),
        )
        .await;
    assert_eq!(message["attachments"][0]["kind"], "encrypted");
    assert_eq!(
        message["attachments"][0]["mime"],
        "application/octet-stream"
    );
    assert!(message["attachments"][0]["name"].is_null());
    assert_eq!(message["audienceRevision"], revision);
    let mut occupied = request.clone();
    occupied["requestId"] = json!(Uuid::new_v4());
    occupied["encryptedAttachments"][0]["data"] = json!("cmVwbGFjZWQ=");
    assert_eq!(
        api.call(
            ha,
            Method::POST,
            &format!("/chat/conversations/{cid}/messages"),
            occupied
        )
        .await
        .0,
        409
    );
    assert_eq!(
        tokio::fs::read(f.state.attachments.join(mid.to_string()).join("0"))
            .await
            .unwrap(),
        b"ciphertext"
    );

    let mut stale = request.clone();
    stale["requestId"] = json!(Uuid::new_v4());
    stale["messageId"] = json!(Uuid::new_v4());
    stale["expectedConversationRevision"] = json!("1");
    assert_eq!(
        api.call(
            ha,
            Method::POST,
            &format!("/chat/conversations/{cid}/messages"),
            stale
        )
        .await
        .0,
        409
    );
    let history = json!({"deviceId":da,"requestId":Uuid::new_v4(),"kind":"toDevice","body":{"event_type":"m.room.encrypted","txn_id":"history","llmn_purpose":"conversationHistory","llmn_conversation_id":cid,"llmn_expected_revision":revision,"messages":{matrix_user(*b):{db.clone():{"ciphertext":"olm-secret"}}}}});
    api.ok(ha, Method::POST, "/crypto/requests", history.clone())
        .await;
    sqlx::query(
        "UPDATE cloud_crypto_devices SET revoked=true WHERE account_id=$1 AND device_id=$2",
    )
    .bind(b)
    .bind(&db)
    .execute(&f.state.pool)
    .await
    .unwrap();
    assert_eq!(
        api.call(ha, Method::POST, "/crypto/requests", history.clone())
            .await
            .0,
        403
    );
    sqlx::query(
        "UPDATE cloud_crypto_devices SET revoked=false WHERE account_id=$1 AND device_id=$2",
    )
    .bind(b)
    .bind(&db)
    .execute(&f.state.pool)
    .await
    .unwrap();
    sqlx::query("DELETE FROM cloud_members WHERE conversation=$1 AND account_id=$2")
        .bind(cid)
        .bind(b)
        .execute(&f.state.pool)
        .await
        .unwrap();
    assert_eq!(
        api.call(ha, Method::POST, "/crypto/requests", history)
            .await
            .0,
        403
    );
    let stored: String = sqlx::query_scalar("SELECT body FROM cloud_messages WHERE id=$1")
        .bind(mid)
        .fetch_one(&f.state.pool)
        .await
        .unwrap();
    assert!(stored.is_empty());
    drop(api);
    f.close().await;
}

#[tokio::test]
async fn opaque_attachments_reject_bad_indexes_before_writing() {
    let dir = tempfile::tempdir().unwrap();
    let id = Uuid::new_v4();
    let upload = connector::crypto::EncryptedAttachment {
        index: 1,
        data: "YQ==".into(),
    };
    assert!(
        crate::chat::save_encrypted_uploads(dir.path(), id, &[upload])
            .await
            .is_err()
    );
    assert!(!dir.path().join(id.to_string()).exists());
}

#[tokio::test]
async fn encrypted_contact_keeps_schedule_metadata_and_ciphertext_only() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let api = Api::new(&f).await;
    let (human, h) = &f.users[0];
    let ai = Uuid::new_v4();
    sqlx::query("INSERT INTO accounts(id,name,kind) VALUES($1,'contact AI','ai')")
        .bind(ai)
        .execute(&f.state.pool)
        .await
        .unwrap();
    let cid = conversation(&f, *human, ai).await;
    let device = registered(&api, h, *human).await;
    sqlx::query("UPDATE cloud_conversations SET crypto_enabled=true WHERE id=$1")
        .bind(cid)
        .execute(&f.state.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO cloud_participation(conversation,enabled) VALUES($1,true)")
        .bind(cid)
        .execute(&f.state.pool)
        .await
        .unwrap();
    let iid = Uuid::new_v4();
    let due = chrono::Utc::now() + chrono::Duration::hours(1);
    let mut blob = api.sealed(*human, &device, cid, iid, 1);
    use base64::Engine;
    blob["content"]["ciphertext"] =
        json!(base64::engine::general_purpose::STANDARD.encode(format!(
            "{}{}",
            "字".repeat(4000),
            "signed-schedule-metadata".repeat(100)
        )));
    api.sign_sealed(&mut blob);
    let request = json!({"requestId":Uuid::new_v4(),"intentId":iid,"deviceId":device,"aiId":ai,"content":"","sealed":blob,"expectedConversationRevision":"1","dueAt":due,"expiresAt":due+chrono::Duration::hours(2),"utcOffsetMinutes":480});
    assert!(serde_json::to_vec(&request).unwrap().len() > 16 * 1024);
    let path = format!("/chat/conversations/{cid}/contact-intents");
    let saved = api.ok(h, Method::POST, &path, request.clone()).await;
    assert_eq!(saved["id"], iid.to_string());
    assert_eq!(saved["content"], "");
    assert_eq!(saved["audienceRevision"], "1");
    assert_eq!(
        api.ok(h, Method::POST, &path, request.clone()).await["id"],
        saved["id"]
    );
    let stored: String =
        sqlx::query_scalar("SELECT content FROM cloud_contact_intents WHERE id=$1")
            .bind(iid)
            .fetch_one(&f.state.pool)
            .await
            .unwrap();
    assert!(stored.is_empty());
    let node = Uuid::new_v4();
    let token = "c".repeat(64);
    sqlx::query("INSERT INTO cloud_ai_bindings(ai_id,version,node_id,token_hash,capabilities) VALUES($1,1,$2,$3,'[\"sealedV1\"]')").bind(ai).bind(node).bind(format!("{:x}",Sha256::digest(token.as_bytes()))).execute(&f.state.pool).await.unwrap();
    let tid = Uuid::new_v4();
    let trigger = json!({"type":"contact","intentId":iid,"creatorId":human,"revision":"2","content":"","sealed":saved["sealed"],"dueAt":saved["dueAt"],"expiresAt":saved["expiresAt"],"utcOffsetMinutes":480,"audienceRevision":"1"});
    sqlx::query("INSERT INTO cloud_node_tasks(id,ai_id,conversation,contact_intent_id,binding_version,conversation_revision,expires_at,trigger) VALUES($1,$2,$3,$4,1,1,now()+interval '3 hours',$5)").bind(tid).bind(ai).bind(cid).bind(iid).bind(trigger).execute(&f.state.pool).await.unwrap();
    sqlx::query("UPDATE cloud_contact_intents SET status='claimed',task_id=$2 WHERE id=$1")
        .bind(iid)
        .bind(tid)
        .execute(&f.state.pool)
        .await
        .unwrap();
    let mut headers = HeaderMap::new();
    headers.insert("authorization", format!("Bearer {token}").parse().unwrap());
    let materials = api
        .ok(
            &headers,
            Method::GET,
            &format!("/node/tasks/{tid}/materials"),
            Value::Null,
        )
        .await;
    assert_eq!(materials["task"]["trigger"]["sealed"], saved["sealed"]);
    assert_eq!(materials["conversation"]["encryption"]["version"], 1);
    let mid = Uuid::new_v4();
    let uploads = [connector::crypto::EncryptedAttachment {
        index: 0,
        data: "Y2lwaGVydGV4dA==".into(),
    }];
    let parts = crate::chat::save_encrypted_uploads(&f.state.attachments, mid, &uploads)
        .await
        .unwrap();
    sqlx::query("INSERT INTO cloud_messages(id,conversation,sender,body,sealed,attachments,crypto_audience_revision) VALUES($1,$2,$3,'',$4,$5,1)").bind(mid).bind(cid).bind(human).bind(api.sealed(*human,&device,cid,mid,1)).bind(parts).execute(&f.state.pool).await.unwrap();
    let client = connector::node::NodeClient::new(&api.url, &token, None).unwrap();
    assert_eq!(
        client
            .attachment(&tid.to_string(), &mid.to_string(), 0, "1")
            .await
            .unwrap(),
        b"ciphertext"
    );
    assert!(
        client
            .attachment(&tid.to_string(), &mid.to_string(), 0, "2")
            .await
            .is_err()
    );
    sqlx::query("UPDATE cloud_messages SET withdrawn=true WHERE id=$1")
        .bind(mid)
        .execute(&f.state.pool)
        .await
        .unwrap();
    assert!(
        client
            .attachment(&tid.to_string(), &mid.to_string(), 0, "1")
            .await
            .is_err()
    );

    let mut plain = request.clone();
    plain["requestId"] = json!(Uuid::new_v4());
    plain["content"] = json!("must not store");
    assert_eq!(api.call(h, Method::POST, &path, plain).await.0, 409);
    let mut stale = request;
    stale["requestId"] = json!(Uuid::new_v4());
    stale["expectedConversationRevision"] = json!("0");
    assert_eq!(api.call(h, Method::POST, &path, stale).await.0, 409);
    drop(api);
    f.close().await;
}

#[tokio::test]
async fn encryption_enable_replays_frozen_intent_and_rechecks_authority() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let api = Api::new(&f).await;
    let (a, ha) = &f.users[0];
    let (b, hb) = &f.users[1];
    let device = registered(&api, ha, *a).await;
    registered(&api, hb, *b).await;
    let group = api
        .ok(
            ha,
            Method::POST,
            "/chat/groups",
            json!({"requestId":Uuid::new_v4(),"name":"enable replay","memberIds":[b]}),
        )
        .await;
    let cid: Uuid = serde_json::from_value(group["id"].clone()).unwrap();
    let path = format!("/chat/conversations/{cid}/encryption");
    let request =
        json!({"requestId":Uuid::new_v4(),"deviceId":device,"expectedConversationRevision":"1"});
    let enabled = api.ok(ha, Method::POST, &path, request.clone()).await;
    let replay = api.ok(ha, Method::POST, &path, request.clone()).await;
    assert_eq!(replay["revision"], enabled["revision"]);
    let mut changed = request.clone();
    changed["expectedConversationRevision"] = enabled["revision"].clone();
    assert_eq!(api.call(ha, Method::POST, &path, changed).await.0, 409);
    sqlx::query(
        "UPDATE cloud_crypto_devices SET revoked=true WHERE account_id=$1 AND device_id=$2",
    )
    .bind(a)
    .bind(&device)
    .execute(&f.state.pool)
    .await
    .unwrap();
    assert_eq!(
        api.call(ha, Method::POST, &path, request.clone()).await.0,
        403
    );
    sqlx::query(
        "UPDATE cloud_crypto_devices SET revoked=false WHERE account_id=$1 AND device_id=$2",
    )
    .bind(a)
    .bind(&device)
    .execute(&f.state.pool)
    .await
    .unwrap();
    sqlx::query("UPDATE cloud_members SET role='member' WHERE conversation=$1 AND account_id=$2")
        .bind(cid)
        .bind(a)
        .execute(&f.state.pool)
        .await
        .unwrap();
    assert_eq!(
        api.call(ha, Method::POST, &path, request.clone()).await.0,
        403
    );
    sqlx::query("DELETE FROM cloud_members WHERE conversation=$1 AND account_id=$2")
        .bind(cid)
        .bind(a)
        .execute(&f.state.pool)
        .await
        .unwrap();
    assert_eq!(api.call(ha, Method::POST, &path, request).await.0, 404);
    drop(api);
    f.close().await;
}

#[tokio::test]
async fn encrypted_group_resources_keep_each_ai_scopes_and_permissions() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let api = Api::new(&f).await;
    let (human, h) = &f.users[0];
    let (other, ho) = &f.users[1];
    let device = registered(&api, h, *human).await;
    let mut agents = Vec::new();
    for n in 0..2 {
        let ai = Uuid::new_v4();
        let node = Uuid::new_v4();
        let token = format!("{n}").repeat(64);
        sqlx::query("INSERT INTO accounts(id,name,kind) VALUES($1,'group AI','ai')")
            .bind(ai)
            .execute(&f.state.pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO cloud_ai_admins VALUES($1,$2,true)")
            .bind(ai)
            .bind(human)
            .execute(&f.state.pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO cloud_ai_bindings(ai_id,version,node_id,token_hash,capabilities) VALUES($1,1,$2,$3,'[\"sealedV1\"]')").bind(ai).bind(node).bind(format!("{:x}",Sha256::digest(token.as_bytes()))).execute(&f.state.pool).await.unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("authorization", format!("Bearer {token}").parse().unwrap());
        let d = registered(&api, &headers, ai).await;
        agents.push((ai, headers, d));
    }
    let group=api.ok(h,Method::POST,"/chat/groups",json!({"requestId":Uuid::new_v4(),"name":"scoped encryption","memberIds":[other,agents[0].0,agents[1].0]})).await;
    let cid: Uuid = serde_json::from_value(group["id"].clone()).unwrap();
    sqlx::query("UPDATE cloud_conversations SET crypto_enabled=true WHERE id=$1")
        .bind(cid)
        .execute(&f.state.pool)
        .await
        .unwrap();
    let mut summary_ids = Vec::new();
    for (ai, headers, node_device) in &agents {
        for kind in ["profile", "memory", "summarySettings", "summary"] {
            let id = Uuid::new_v4();
            let conversation = (kind != "profile").then_some(cid);
            let mut blob = api.sealed(*human, &device, cid, id, 1);
            blob["roomId"] = json!(connector::crypto::resource_room(
                &ai.to_string(),
                kind,
                conversation.map(|c| c.to_string()).as_deref()
            ));
            api.sign_sealed(&mut blob);
            let payload = json!({"requestId":Uuid::new_v4(),"deviceId":device,"aiId":ai,"conversationId":conversation,"kind":kind,"expectedRevision":"0","sealed":blob,"sources":[],"tombstone":null});
            let saved = api
                .ok(h, Method::PUT, &format!("/crypto/resources/{id}"), payload)
                .await;
            assert_eq!(saved["aiId"], ai.to_string());
            api.ok(
                headers,
                Method::POST,
                &format!("/crypto/resources/{id}/applied"),
                json!({"deviceId":node_device,"revision":"1","status":"applied"}),
            )
            .await;
            if kind == "summary" {
                summary_ids.push(id);
            }
        }
        let memory = api
            .ok(
                ho,
                Method::GET,
                &format!("/crypto/resources?aiId={ai}&conversationId={cid}&kind=memory"),
                Value::Null,
            )
            .await;
        assert_eq!(memory["items"].as_array().unwrap().len(), 1);
        assert_eq!(
            api.call(
                ho,
                Method::GET,
                &format!("/crypto/resources?aiId={ai}&conversationId={cid}&kind=summary"),
                Value::Null
            )
            .await
            .0,
            403
        );
    }
    for (index, (ai, headers, _)) in agents.iter().enumerate() {
        let summaries = api
            .ok(
                headers,
                Method::GET,
                &format!("/crypto/resources?aiId={ai}&conversationId={cid}&kind=summary"),
                Value::Null,
            )
            .await;
        assert_eq!(summaries["items"].as_array().unwrap().len(), 1);
        assert_eq!(summaries["items"][0]["id"], summary_ids[index].to_string());
        assert_eq!(summaries["items"][0]["applied"]["status"], "applied");
        let other_ai = agents[1 - index].0;
        assert_eq!(
            api.call(
                headers,
                Method::GET,
                &format!("/crypto/resources?aiId={other_ai}&conversationId={cid}&kind=summary"),
                Value::Null
            )
            .await
            .0,
            403
        );
    }
    let removed = agents[0].0;
    api.ok(
        h,
        Method::DELETE,
        &format!("/chat/groups/{cid}/members/{removed}"),
        json!({"requestId":Uuid::new_v4(),"expectedRevision":"1"}),
    )
    .await;
    api.ok(
        h,
        Method::POST,
        &format!("/chat/groups/{cid}/members"),
        json!({"requestId":Uuid::new_v4(),"expectedRevision":"2","accountId":removed}),
    )
    .await;
    let mut settings_id = None;
    for kind in ["memory", "summary", "summarySettings"] {
        let items = api
            .ok(
                &agents[0].1,
                Method::GET,
                &format!("/crypto/resources?aiId={removed}&conversationId={cid}&kind={kind}"),
                Value::Null,
            )
            .await;
        let item = &items["items"][0];
        assert_eq!(item["tombstone"], "stale");
        assert!(item["sealed"].is_null());
        assert_eq!(item["revision"], "2");
        api.ok(
            &agents[0].1,
            Method::POST,
            &format!("/crypto/resources/{}/applied", item["id"].as_str().unwrap()),
            json!({"deviceId":agents[0].2,"revision":"2","status":"applied"}),
        )
        .await;
        if kind == "summarySettings" {
            settings_id = item["id"].as_str().map(str::to_owned);
        }
    }
    let other_ai = agents[1].0;
    let unaffected = api
        .ok(
            &agents[1].1,
            Method::GET,
            &format!("/crypto/resources?aiId={other_ai}&conversationId={cid}&kind=summary"),
            Value::Null,
        )
        .await;
    assert_eq!(unaffected["items"][0]["revision"], "1");
    assert!(unaffected["items"][0]["tombstone"].is_null());
    let id = settings_id.unwrap();
    let item: Uuid = id.parse().unwrap();
    let mut blob = api.sealed(*human, &device, cid, item, 3);
    blob["roomId"] = json!(connector::crypto::resource_room(
        &removed.to_string(),
        "summarySettings",
        Some(&cid.to_string())
    ));
    api.sign_sealed(&mut blob);
    let participants=api.ok(h,Method::GET,&format!("/crypto/resource-participants?aiId={removed}&conversationId={cid}&kind=summarySettings"),Value::Null).await;
    let mut save = json!({"requestId":Uuid::new_v4(),"deviceId":device,"aiId":removed,"conversationId":cid,"kind":"summarySettings","expectedRevision":"1","expectedAudienceRevision":participants["revision"],"sealed":blob,"sources":[],"tombstone":null});
    assert_eq!(
        api.call(
            h,
            Method::PUT,
            &format!("/crypto/resources/{id}"),
            save.clone()
        )
        .await
        .0,
        409
    );
    save["expectedRevision"] = json!("2");
    let enabled = api
        .ok(h, Method::PUT, &format!("/crypto/resources/{id}"), save)
        .await;
    assert_eq!(enabled["revision"], "3");
    assert!(enabled["tombstone"].is_null());
    drop(api);
    f.close().await;
}

#[tokio::test]
async fn encrypted_uploads_recover_partial_files_and_fixed_id_retries() {
    use base64::Engine;
    let root = tempfile::tempdir().unwrap();
    let id = Uuid::new_v4();
    let dir = root.path().join(id.to_string());
    tokio::fs::create_dir_all(&dir).await.unwrap();
    tokio::fs::write(dir.join("0"), b"partial previous final")
        .await
        .unwrap();
    tokio::fs::write(dir.join("0.pending"), b"partial interrupted write")
        .await
        .unwrap();
    let upload = connector::crypto::EncryptedAttachment {
        index: 0,
        data: base64::engine::general_purpose::STANDARD.encode(b"frozen ciphertext"),
    };
    let parts = crate::chat::save_encrypted_uploads(root.path(), id, std::slice::from_ref(&upload))
        .await
        .unwrap();
    assert_eq!(
        tokio::fs::read(dir.join("0")).await.unwrap(),
        b"frozen ciphertext"
    );
    assert!(!dir.join("0.pending").exists());
    assert_eq!(
        crate::chat::save_encrypted_uploads(root.path(), id, &[upload])
            .await
            .unwrap(),
        parts
    );
}

#[tokio::test]
async fn history_scan_allows_chat_and_rejects_concurrent_changes_before_freeze() {
    use tokio::time::{Duration, sleep, timeout};
    let Some(f) = Fixture::new().await else {
        return;
    };
    let api = Api::new(&f).await;
    let (a, h) = &f.users[0];
    let cid = conversation(&f, *a, f.users[1].0).await;
    let other = conversation(&f, *a, f.users[2].0).await;
    let device = registered(&api, h, *a).await;
    let mut command = json!({"conversationId":cid});
    for starting in [false, true] {
        // Stall this schema's scan after its snapshot is established. Ordinary
        // human-to-human sends do not need the contact-intents table.
        let mut barrier = f.state.pool.begin().await.unwrap();
        sqlx::query("LOCK TABLE cloud_contact_intents IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *barrier)
            .await
            .unwrap();
        let target = if starting { cid } else { other };
        let write = async {
            timeout(Duration::from_secs(10), async {
                while !sqlx::query_scalar::<_,bool>("SELECT EXISTS(SELECT FROM pg_locks WHERE relation='cloud_contact_intents'::regclass AND NOT granted)")
                    .fetch_one(&f.state.pool).await.unwrap() {
                    sleep(Duration::from_millis(10)).await;
                }
                api.ok(h,Method::POST,&format!("/chat/conversations/{target}/messages"),
                    json!({"requestId":Uuid::new_v4(),"text":"while scanning"})).await;
            }).await.expect("a history scan must not block chat writes");
            barrier.rollback().await.unwrap();
        };
        let route = if starting {
            "/crypto/history-migrations"
        } else {
            "/crypto/history-migrations/preview"
        };
        let ((status, response), ()) =
            tokio::join!(api.call(h, Method::POST, route, command.clone()), write);
        if starting {
            assert_eq!(status, 409, "{response}");
            assert!(
                !sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS(SELECT FROM cloud_history_migrations WHERE conversation=$1)"
                )
                .bind(cid)
                .fetch_one(&f.state.pool)
                .await
                .unwrap()
            );
        } else {
            assert_eq!(status, 200, "{response}");
            assert_eq!(response["messageCount"], 0);
            command = api.command(*a,"history.begin",json!({"conversationId":cid,"deviceId":device,
                "requestId":Uuid::new_v4(),"expectedConversationRevision":response["conversationRevision"],
                "sourceDigest":response["sourceDigest"],"localPendingResolved":true,
                "backupDigest":"a".repeat(64),"recoveryDigest":"b".repeat(64)}));
        }
    }
    api.task.abort();
    f.close().await;
}

#[tokio::test]
async fn history_conversion_preserves_identity_sources_readstate_and_private_backups() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let api = Api::new(&f).await;
    let (a, ha) = &f.users[0];
    let (b, hb) = &f.users[1];
    let cid = conversation(&f, *a, *b).await;
    let original=api.ok(hb,Method::POST,&format!("/chat/conversations/{cid}/messages"),json!({"requestId":Uuid::new_v4(),"text":"old author's words","files":[{"name":"old.txt","mime":"text/plain","data":"b2xkLWJ5dGVz"}]})).await;
    let mid: Uuid = serde_json::from_value(original["id"].clone()).unwrap();
    sqlx::query("UPDATE cloud_messages SET revision=4,crypto_audience_revision=9 WHERE id=$1")
        .bind(mid)
        .execute(&f.state.pool)
        .await
        .unwrap();
    let reply = api
        .ok(
            ha,
            Method::POST,
            &format!("/chat/conversations/{cid}/messages"),
            json!({"requestId":Uuid::new_v4(),"text":"reply history","replyTo":mid}),
        )
        .await;
    let replyid: Uuid = serde_json::from_value(reply["id"].clone()).unwrap();
    sqlx::query("INSERT INTO cloud_reference_sources(message_id,conversation,source_id,source_revision) VALUES($1,$2,$3,4)").bind(replyid).bind(cid).bind(mid).execute(&f.state.pool).await.unwrap();
    sqlx::query("UPDATE cloud_list SET read_position=$3 WHERE owner=$1 AND conversation=$2")
        .bind(a)
        .bind(cid)
        .bind(
            original["position"]
                .as_str()
                .unwrap()
                .parse::<i64>()
                .unwrap(),
        )
        .execute(&f.state.pool)
        .await
        .unwrap();
    let ai = Uuid::new_v4();
    sqlx::query("INSERT INTO accounts(id,name,kind) VALUES($1,'former AI','ai')")
        .bind(ai)
        .execute(&f.state.pool)
        .await
        .unwrap();
    let intent = Uuid::new_v4();
    sqlx::query("INSERT INTO cloud_contact_intents(id,conversation,creator_id,ai_id,content,due_at,expires_at,utc_offset_minutes,status,revision) VALUES($1,$2,$3,$4,'old intent',now()-interval '2 day',now()-interval '1 day',480,'cancelled',7)").bind(intent).bind(cid).bind(b).bind(ai).execute(&f.state.pool).await.unwrap();
    sqlx::query("UPDATE cloud_conversations SET read_only=true WHERE id=$1")
        .bind(cid)
        .execute(&f.state.pool)
        .await
        .unwrap();
    let device = registered(&api, ha, *a).await;
    let preview = api
        .ok(
            ha,
            Method::POST,
            "/crypto/history-migrations/preview",
            json!({"conversationId":cid}),
        )
        .await;
    let begin = api.command(*a, "history.begin", json!({"requestId":Uuid::new_v4(),"deviceId":device,"conversationId":cid,"expectedConversationRevision":preview["conversationRevision"],"sourceDigest":preview["sourceDigest"],"backupDigest":"a".repeat(64),"recoveryDigest":"b".repeat(64),"localPendingResolved":true}));
    let mut unsigned = begin.clone();
    unsigned.as_object_mut().unwrap().remove("proof");
    assert_eq!(
        api.call(ha, Method::POST, "/crypto/history-migrations", unsigned)
            .await
            .0,
        403
    );
    let started = api
        .ok(
            ha,
            Method::POST,
            "/crypto/history-migrations",
            begin.clone(),
        )
        .await;
    assert_eq!(
        api.ok(
            ha,
            Method::POST,
            "/crypto/history-migrations",
            begin.clone()
        )
        .await["id"],
        started["id"]
    );
    let mut competing = begin.clone();
    competing.as_object_mut().unwrap().remove("proof");
    competing["requestId"] = json!(Uuid::new_v4());
    let competing = api.command(*a, "history.begin", competing);
    assert_eq!(
        api.call(ha, Method::POST, "/crypto/history-migrations", competing)
            .await
            .0,
        409
    );
    let id: Uuid = serde_json::from_value(started["id"].clone()).unwrap();
    assert_eq!(
        api.ok(
            ha,
            Method::GET,
            &format!("/crypto/history-migrations?conversationId={cid}"),
            Value::Null
        )
        .await["migration"]["id"],
        started["id"]
    );
    let finish = api.command(
        *a,
        &format!("history.finish:{id}"),
        json!({"requestId":Uuid::new_v4(),"deviceId":device,"verificationDigest":"c".repeat(64)}),
    );
    let mut unsigned_finish = finish.clone();
    unsigned_finish.as_object_mut().unwrap().remove("proof");
    assert_eq!(
        api.call(
            ha,
            Method::POST,
            &format!("/crypto/history-migrations/{id}/finish"),
            unsigned_finish
        )
        .await
        .0,
        403
    );
    assert_eq!(
        api.call(
            ha,
            Method::POST,
            &format!("/crypto/history-migrations/{id}/finish"),
            finish.clone()
        )
        .await
        .0,
        409
    );
    let list = api
        .ok(
            ha,
            Method::GET,
            &format!("/crypto/history-migrations/{id}/items?includeConverted=true"),
            Value::Null,
        )
        .await;
    assert_eq!(list["items"].as_array().unwrap().len(), 3);
    let old_message = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == mid.to_string())
        .unwrap();
    assert_eq!(old_message["originalAudienceRevision"], "9");
    for entry in list["items"].as_array().unwrap() {
        let item: Uuid = serde_json::from_value(entry["id"].clone()).unwrap();
        let kind = entry["kind"].as_str().unwrap();
        let rev = entry["revision"].as_str().unwrap().parse::<u32>().unwrap();
        let mut blob = api.sealed(*a, &device, cid, item, rev);
        blob["eventId"] = json!(format!(
            "${item}.{}.migration.{id}",
            if kind == "contactIntent" { 1 } else { rev }
        ));
        api.sign_sealed(&mut blob);
        let mut command = json!({"requestId":Uuid::new_v4(),"deviceId":device,"expectedRevision":entry["revision"],"sourceDigest":entry["sourceDigest"],"sealed":blob});
        if item == mid {
            command["encryptedAttachments"] = json!([{"index":0,"data":"bmV3LWNpcGhlcg=="}]);
        }
        let path = format!("/crypto/history-migrations/{id}/items/{kind}/{item}");
        if item == mid {
            tokio::fs::write(
                f.state.attachments.join(mid.to_string()).join("0"),
                b"unexpected changed bytes",
            )
            .await
            .unwrap();
            assert_eq!(
                api.call(ha, Method::PUT, &path, command.clone()).await.0,
                409
            );
            tokio::fs::write(
                f.state.attachments.join(mid.to_string()).join("0"),
                b"old-bytes",
            )
            .await
            .unwrap();
        }
        let converted = api.ok(ha, Method::PUT, &path, command.clone()).await;
        assert_eq!(
            api.ok(ha, Method::PUT, &path, command.clone()).await,
            converted
        );
        assert_eq!(
            converted["record"]["historyMigration"]["actorId"],
            a.to_string()
        );
        assert_eq!(converted["record"]["revision"], entry["revision"]);
        if item == mid {
            assert_eq!(converted["record"]["senderId"], b.to_string());
            assert_eq!(converted["record"]["position"], original["position"]);
        }
        command["sourceDigest"] = json!("0".repeat(64));
        assert_eq!(api.call(ha, Method::PUT, &path, command).await.0, 409);
    }
    assert_eq!(
        tokio::fs::read(f.state.attachments.join(mid.to_string()).join("0"))
            .await
            .unwrap(),
        b"old-bytes"
    );
    let response = Client::new()
        .get(format!(
            "{}/api/chat/messages/{mid}/attachments/0?revision=4",
            api.url
        ))
        .headers(ha.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(response.bytes().await.unwrap().as_ref(), b"new-cipher");
    let done = api
        .ok(
            ha,
            Method::POST,
            &format!("/crypto/history-migrations/{id}/finish"),
            finish.clone(),
        )
        .await;
    assert_eq!(done["state"], "complete");
    assert_eq!(
        api.ok(
            ha,
            Method::GET,
            &format!("/crypto/history-migrations?conversationId={cid}"),
            Value::Null
        )
        .await["migration"]["state"],
        "complete"
    );

    assert_eq!(
        api.ok(
            ha,
            Method::POST,
            &format!("/crypto/history-migrations/{id}/finish"),
            finish
        )
        .await["state"],
        "complete"
    );
    let init = api.ok(ha, Method::GET, "/chat/init", Value::Null).await;
    let conv = init["conversations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == cid.to_string())
        .unwrap();
    assert_eq!(conv["encryption"]["historyComplete"], true);
    assert_eq!(conv["encryption"]["activationPosition"], "0");
    assert_eq!(conv["readOnly"], true);
    assert_eq!(conv["readPosition"], original["position"]);
    let sources: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM cloud_reference_sources WHERE source_id=$1 AND source_revision=4",
    )
    .bind(mid)
    .fetch_one(&f.state.pool)
    .await
    .unwrap();
    assert_eq!(sources, 1);
    let tasks: i64 =
        sqlx::query_scalar("SELECT count(*) FROM cloud_node_tasks WHERE conversation=$1")
            .bind(cid)
            .fetch_one(&f.state.pool)
            .await
            .unwrap();
    assert_eq!(tasks, 0);
    drop(api);
    f.close().await;
}

#[tokio::test]
async fn forced_encryption_rejects_plain_paths_and_reports_requirement() {
    let Some(mut f) = Fixture::new().await else {
        return;
    };
    Arc::get_mut(&mut f.state).unwrap().require_encryption = true;
    let api = Api::new(&f).await;
    let (a, h) = &f.users[0];
    let cid = conversation(&f, *a, f.users[1].0).await;
    assert_eq!(
        api.ok(h, Method::GET, "/chat/init", Value::Null).await["requireEncryption"],
        true
    );
    assert_eq!(
        api.call(
            h,
            Method::POST,
            &format!("/chat/conversations/{cid}/messages"),
            json!({"requestId":Uuid::new_v4(),"text":"plain"})
        )
        .await
        .0,
        409
    );
    assert_eq!(
        api.call(
            h,
            Method::POST,
            &format!("/chat/conversations/{cid}/contact-intents"),
            json!({"requestId":Uuid::new_v4(),"content":"plain"})
        )
        .await
        .0,
        409
    );
    assert_eq!(
        api.call(h, Method::POST, "/migration/import", json!({}))
            .await
            .0,
        409
    );
    drop(api);
    f.close().await;
}

#[tokio::test]
async fn history_migration_freezes_content_but_allows_revocation_and_repreview() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let api = Api::new(&f).await;
    let (a, ha) = &f.users[0];
    let (_, hb) = &f.users[1];
    let device = registered(&api, ha, *a).await;
    let group=api.ok(ha,Method::POST,"/chat/groups",json!({"requestId":Uuid::new_v4(),"name":"migration conflict","memberIds":[f.users[1].0]})).await;
    let cid: Uuid = serde_json::from_value(group["id"].clone()).unwrap();
    let removed = api
        .ok(
            ha,
            Method::POST,
            &format!("/chat/conversations/{cid}/messages"),
            json!({"requestId":Uuid::new_v4(),"text":"retract before freeze"}),
        )
        .await;
    let withdraw_path = format!(
        "/chat/messages/{}/withdraw",
        removed["id"].as_str().unwrap()
    );
    let withdraw = json!({"requestId":Uuid::new_v4(),"expectedRevision":"1"});
    api.ok(ha, Method::POST, &withdraw_path, withdraw.clone())
        .await;
    let message = api
        .ok(
            ha,
            Method::POST,
            &format!("/chat/conversations/{cid}/messages"),
            json!({"requestId":Uuid::new_v4(),"text":"original"}),
        )
        .await;
    let mid: Uuid = serde_json::from_value(message["id"].clone()).unwrap();
    assert_eq!(
        api.call(
            hb,
            Method::POST,
            "/crypto/history-migrations/preview",
            json!({"conversationId":cid})
        )
        .await
        .0,
        403
    );
    let preview = api
        .ok(
            ha,
            Method::POST,
            "/crypto/history-migrations/preview",
            json!({"conversationId":cid}),
        )
        .await;
    let mut request = json!({"requestId":Uuid::new_v4(),"deviceId":device,"conversationId":cid,"expectedConversationRevision":preview["conversationRevision"],"sourceDigest":preview["sourceDigest"],"backupDigest":"a".repeat(64),"recoveryDigest":"b".repeat(64),"localPendingResolved":true});
    let first = api
        .ok(
            ha,
            Method::POST,
            "/crypto/history-migrations",
            api.command(*a, "history.begin", request.clone()),
        )
        .await;
    let old_id = first["id"].as_str().unwrap();
    assert_eq!(
        api.ok(ha, Method::POST, &withdraw_path, withdraw).await["status"],
        "withdrawn"
    );
    assert_eq!(
        api.call(
            ha,
            Method::POST,
            &format!("/chat/conversations/{cid}/messages"),
            json!({"requestId":Uuid::new_v4(),"text":"must not send"})
        )
        .await
        .0,
        409
    );
    api.ok(
        ha,
        Method::POST,
        &format!("/chat/groups/{cid}/members"),
        json!({"requestId":Uuid::new_v4(),"expectedRevision":"1","accountId":f.users[2].0}),
    )
    .await;
    assert_eq!(
        api.ok(
            ha,
            Method::GET,
            &format!("/crypto/history-migrations/{old_id}"),
            Value::Null
        )
        .await["state"],
        "conflicted"
    );
    let preview = api
        .ok(
            ha,
            Method::POST,
            "/crypto/history-migrations/preview",
            json!({"conversationId":cid}),
        )
        .await;
    request["requestId"] = json!(Uuid::new_v4());
    request["expectedConversationRevision"] = preview["conversationRevision"].clone();
    request["sourceDigest"] = preview["sourceDigest"].clone();
    let next = api
        .ok(
            ha,
            Method::POST,
            "/crypto/history-migrations",
            api.command(*a, "history.begin", request),
        )
        .await;
    let id: Uuid = serde_json::from_value(next["id"].clone()).unwrap();
    assert_ne!(next["id"], first["id"]);
    let list = api
        .ok(
            ha,
            Method::GET,
            &format!("/crypto/history-migrations/{id}/items"),
            Value::Null,
        )
        .await;
    let entry = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == mid.to_string())
        .unwrap();
    let mut blob = api.sealed(*a, &device, cid, mid, 1);
    blob["eventId"] = json!(format!("${mid}.1.migration.{id}"));
    api.sign_sealed(&mut blob);
    api.ok(ha,Method::PUT,&format!("/crypto/history-migrations/{id}/items/message/{mid}"),json!({"requestId":Uuid::new_v4(),"deviceId":device,"expectedRevision":"1","sourceDigest":entry["sourceDigest"],"sealed":blob})).await;
    api.ok(
        ha,
        Method::POST,
        &format!("/crypto/history-migrations/{id}/finish"),
        api.command(*a, &format!("history.finish:{id}"), json!({"requestId":Uuid::new_v4(),"deviceId":device,"verificationDigest":"c".repeat(64)})),
    )
    .await;
    let edited=api.ok(ha,Method::PATCH,&format!("/chat/messages/{mid}"),json!({"requestId":Uuid::new_v4(),"text":"","expectedRevision":"1","expectedConversationRevision":"2","sealed":api.sealed(*a,&device,cid,mid,2)})).await;
    assert!(edited["historyMigration"].is_null());
    assert_eq!(edited["revision"], "2");
    sqlx::query("UPDATE cloud_conversations SET read_only=true WHERE id=$1")
        .bind(cid)
        .execute(&f.state.pool)
        .await
        .unwrap();
    assert_eq!(
        api.call(
            hb,
            Method::POST,
            "/crypto/history-migrations/preview",
            json!({"conversationId":cid})
        )
        .await
        .0,
        403
    );
    drop(api);
    f.close().await;
}

#[tokio::test]
async fn migrated_materials_require_node_history_capability() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let api = Api::new(&f).await;
    let human = f.users[0].0;
    let ai = Uuid::new_v4();
    let node = Uuid::new_v4();
    let token = "d".repeat(64);
    sqlx::query("INSERT INTO accounts(id,name,kind) VALUES($1,'old node AI','ai')")
        .bind(ai)
        .execute(&f.state.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO cloud_ai_bindings(ai_id,version,node_id,token_hash,capabilities) VALUES($1,1,$2,$3,'[\"sealedV1\"]')").bind(ai).bind(node).bind(format!("{:x}",Sha256::digest(token.as_bytes()))).execute(&f.state.pool).await.unwrap();
    let cid = conversation(&f, human, ai).await;
    let mid = Uuid::new_v4();
    let migration = Uuid::new_v4();
    let device = Uuid::new_v4().to_string();
    api.ensure_key(&device);
    api.ensure_key(&format!("master:{human}"));
    sqlx::query("UPDATE cloud_conversations SET crypto_enabled=true,crypto_history_complete=true WHERE id=$1").bind(cid).execute(&f.state.pool).await.unwrap();
    sqlx::query("INSERT INTO cloud_messages(id,conversation,sender,body,sealed,history_migration) VALUES($1,$2,$3,'',$4,$5)").bind(mid).bind(cid).bind(human).bind(api.sealed(human,&device,cid,mid,1)).bind(json!({"id":migration,"actorId":human,"sourceDigest":"a".repeat(64)})).execute(&f.state.pool).await.unwrap();
    let tid = Uuid::new_v4();
    sqlx::query("INSERT INTO cloud_node_tasks(id,ai_id,conversation,input_id,input_revision,binding_version,expires_at,trigger) VALUES($1,$2,$3,$4,1,1,now()+interval '1 hour',$5)").bind(tid).bind(ai).bind(cid).bind(mid).bind(json!({"type":"message","messageId":mid,"inputIds":[mid]})).execute(&f.state.pool).await.unwrap();
    let mut headers = HeaderMap::new();
    headers.insert("authorization", format!("Bearer {token}").parse().unwrap());
    let path = format!("/node/tasks/{tid}/materials");
    let rejected = api.call(&headers, Method::GET, &path, Value::Null).await;
    assert_eq!(rejected.0, 409);
    assert_eq!(rejected.1["code"], "history_migration_unsupported");
    sqlx::query("UPDATE cloud_ai_bindings SET capabilities='[\"sealedV1\",\"historyMigrationV1\"]' WHERE ai_id=$1").bind(ai).execute(&f.state.pool).await.unwrap();
    let materials = api.ok(&headers, Method::GET, &path, Value::Null).await;
    assert_eq!(
        materials["messages"][0]["historyMigration"]["id"],
        migration.to_string()
    );
    drop(api);
    f.close().await;
}

#[tokio::test]
async fn history_commit_receipts_survive_device_recovery_and_recheck_current_authority() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let api = Api::new(&f).await;
    let (a, ha) = &f.users[0];
    let (b, hb) = &f.users[1];
    let device = registered(&api, ha, *a).await;
    let group = api
        .ok(
            ha,
            Method::POST,
            "/chat/groups",
            json!({"requestId":Uuid::new_v4(),"name":"receipt recovery","memberIds":[b]}),
        )
        .await;
    let cid: Uuid = serde_json::from_value(group["id"].clone()).unwrap();
    let original = api
        .ok(
            ha,
            Method::POST,
            &format!("/chat/conversations/{cid}/messages"),
            json!({"requestId":Uuid::new_v4(),"text":"old receipt source"}),
        )
        .await;
    let mid: Uuid = serde_json::from_value(original["id"].clone()).unwrap();
    let preview = api
        .ok(
            ha,
            Method::POST,
            "/crypto/history-migrations/preview",
            json!({"conversationId":cid}),
        )
        .await;
    let begin = api.command(*a, "history.begin", json!({"requestId":Uuid::new_v4(),"deviceId":device,"conversationId":cid,"expectedConversationRevision":preview["conversationRevision"],"sourceDigest":preview["sourceDigest"],"backupDigest":"a".repeat(64),"recoveryDigest":"b".repeat(64),"localPendingResolved":true}));
    let started = api
        .ok(
            ha,
            Method::POST,
            "/crypto/history-migrations",
            begin.clone(),
        )
        .await;
    let id: Uuid = serde_json::from_value(started["id"].clone()).unwrap();
    let entries = api
        .ok(
            ha,
            Method::GET,
            &format!("/crypto/history-migrations/{id}/items"),
            Value::Null,
        )
        .await;
    let mut blob = api.sealed(*a, &device, cid, mid, 1);
    blob["eventId"] = json!(format!("${mid}.1.migration.{id}"));
    api.sign_sealed(&mut blob);
    let conversion = json!({"requestId":Uuid::new_v4(),"deviceId":device,"expectedRevision":"1","sourceDigest":entries["items"][0]["sourceDigest"],"sealed":blob});
    let item_path = format!("/crypto/history-migrations/{id}/items/message/{mid}");
    api.ok(ha, Method::PUT, &item_path, conversion.clone())
        .await;
    let survivor = registered(&api, ha, *a).await;
    api.ok(
        ha,
        Method::POST,
        &format!("/crypto/devices/{device}/revoke"),
        api.command(
            *a,
            "revoke",
            json!({"deviceId":survivor,"accountId":a,"target":device}),
        ),
    )
    .await;
    assert_eq!(
        api.call(ha, Method::PUT, &item_path, conversion.clone())
            .await
            .0,
        403
    );
    for (operation, command) in [
        ("begin".to_owned(), begin.clone()),
        (format!("{id}:message:{mid}"), conversion),
    ] {
        let path = format!(
            "/crypto/history-migration-receipts/{}",
            command["requestId"].as_str().unwrap()
        );
        let response = api.ok(ha, Method::GET, &path, Value::Null).await;
        let fingerprint = format!(
            "{:x}",
            Sha256::digest(json!([operation, command]).to_string().as_bytes())
        );
        assert_eq!(response["receipt"]["fingerprint"], fingerprint);
        assert_eq!(response["receipt"]["migration"]["id"], id.to_string());
        assert!(api.ok(hb, Method::GET, &path, Value::Null).await["receipt"].is_null());
    }
    assert!(
        api.ok(
            ha,
            Method::GET,
            &format!("/crypto/history-migration-receipts/{}", Uuid::new_v4()),
            Value::Null
        )
        .await["receipt"]
            .is_null()
    );
    let recovered = registered(&api, ha, *a).await;
    let finish = api.command(*a, &format!("history.finish:{id}"), json!({"requestId":Uuid::new_v4(),"deviceId":recovered,"verificationDigest":"c".repeat(64)}));
    api.ok(
        ha,
        Method::POST,
        &format!("/crypto/history-migrations/{id}/finish"),
        finish.clone(),
    )
    .await;
    let response = api
        .ok(
            ha,
            Method::GET,
            &format!(
                "/crypto/history-migration-receipts/{}",
                finish["requestId"].as_str().unwrap()
            ),
            Value::Null,
        )
        .await;
    assert_eq!(
        response["receipt"]["fingerprint"],
        format!(
            "{:x}",
            Sha256::digest(
                json!([format!("finish:{id}"), finish])
                    .to_string()
                    .as_bytes()
            )
        )
    );
    assert_eq!(response["receipt"]["migration"]["state"], "complete");
    let preview = api
        .ok(
            ha,
            Method::POST,
            "/crypto/history-migrations/preview",
            json!({"conversationId":cid}),
        )
        .await;
    let next = api.command(*a, "history.begin", json!({"requestId":Uuid::new_v4(),"deviceId":recovered,"conversationId":cid,"expectedConversationRevision":preview["conversationRevision"],"sourceDigest":preview["sourceDigest"],"backupDigest":"a".repeat(64),"recoveryDigest":"b".repeat(64),"localPendingResolved":true}));
    api.ok(ha, Method::POST, "/crypto/history-migrations", next.clone())
        .await;
    api.ok(ha,Method::PUT,&format!("/chat/groups/{cid}"),json!({"requestId":Uuid::new_v4(),"expectedRevision":"1","name":"membership revision changed"})).await;
    let path = format!(
        "/crypto/history-migration-receipts/{}",
        next["requestId"].as_str().unwrap()
    );
    assert_eq!(
        api.ok(ha, Method::GET, &path, Value::Null).await["receipt"]["migration"]["state"],
        "conflicted"
    );
    api.ok(
        ha,
        Method::POST,
        &format!("/chat/groups/{cid}/owner"),
        json!({"requestId":Uuid::new_v4(),"expectedRevision":"2","accountId":b}),
    )
    .await;
    assert_eq!(api.call(ha, Method::GET, &path, Value::Null).await.0, 403);
    assert!(api.ok(hb, Method::GET, &path, Value::Null).await["receipt"].is_null());
    api.ok(
        hb,
        Method::DELETE,
        &format!("/chat/groups/{cid}/members/{a}"),
        json!({"requestId":Uuid::new_v4(),"expectedRevision":"3"}),
    )
    .await;
    assert_eq!(api.call(ha, Method::GET, &path, Value::Null).await.0, 403);
    drop(api);
    f.close().await;
}
#[tokio::test]
async fn history_upgrade_preserves_old_receipts_and_fences_late_unsigned_controls() {
    let Some(f) = Fixture::new_through(14).await else {
        return;
    };
    let api = Api::new(&f).await;
    let (actor, headers) = &f.users[0];
    let cid = conversation(&f, *actor, f.users[1].0).await;
    let pending_cid = conversation(&f, *actor, f.users[2].0).await;
    let device = registered(&api, headers, *actor).await;
    let original = json!({"requestId":Uuid::new_v4(),"deviceId":device,"conversationId":cid,"expectedConversationRevision":"1","sourceDigest":"a".repeat(64),"backupDigest":"b".repeat(64),"recoveryDigest":"c".repeat(64),"localPendingResolved":true});
    let id = Uuid::new_v4();
    let insert_old = "INSERT INTO cloud_history_migrations(id,conversation,actor_id,conversation_revision,source_digest,backup_digest,recovery_digest) VALUES($1,$2,$3,1,$4,$5,$6)";
    let mut tx = f.state.pool.begin().await.unwrap();
    sqlx::query(insert_old)
        .bind(id)
        .bind(cid)
        .bind(actor)
        .bind("a".repeat(64))
        .bind("b".repeat(64))
        .bind("c".repeat(64))
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE cloud_conversations SET history_migration=$2 WHERE id=$1")
        .bind(cid)
        .bind(id)
        .execute(&mut *tx)
        .await
        .unwrap();
    let fingerprint = format!(
        "{:x}",
        Sha256::digest(json!(["begin", original]).to_string().as_bytes())
    );
    let request_id = Uuid::parse_str(original["requestId"].as_str().unwrap()).unwrap();
    sqlx::query("INSERT INTO cloud_history_receipts(actor_id,request_id,fingerprint,migration_id) VALUES($1,$2,$3,$4)").bind(actor).bind(request_id).bind(&fingerprint).bind(id).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();

    crate::db::migrator().run(&f.state.pool).await.unwrap();
    let receipt_path =
        |req, room| format!("/crypto/history-migration-receipts/{req}?legacyConversationId={room}");
    let committed = api
        .ok(
            headers,
            Method::GET,
            &receipt_path(request_id, cid),
            Value::Null,
        )
        .await;
    assert_eq!(committed["receipt"]["fingerprint"], fingerprint);
    assert_eq!(committed["receipt"]["migration"]["id"], id.to_string());
    for room in [cid, pending_cid] {
        let absent = api
            .ok(
                headers,
                Method::GET,
                &receipt_path(Uuid::new_v4(), room),
                Value::Null,
            )
            .await;
        assert_eq!(
            absent,
            json!({"receipt":null,"unsignedControlFence":"device-proof-v1"})
        );
    }
    let mut late = f.state.pool.begin().await.unwrap();
    crate::nodes::lock(&mut late).await.unwrap();
    let error = sqlx::query(insert_old)
        .bind(Uuid::new_v4())
        .bind(pending_cid)
        .bind(actor)
        .bind("a".repeat(64))
        .bind("b".repeat(64))
        .bind("c".repeat(64))
        .execute(&mut *late)
        .await
        .unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("42501")
    );
    late.rollback().await.unwrap();
    let mut late = f.state.pool.begin().await.unwrap();
    crate::nodes::lock(&mut late).await.unwrap();
    let error = sqlx::query("UPDATE cloud_history_migrations SET state='complete' WHERE id=$1")
        .bind(id)
        .execute(&mut *late)
        .await
        .unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("42501")
    );
    late.rollback().await.unwrap();

    let finish_path = format!("/crypto/history-migrations/{id}/finish");
    let mut finish = json!({"requestId":Uuid::new_v4(),"deviceId":device,"verificationDigest":"d".repeat(64),"recoveryDigests":["c".repeat(64)]});
    assert_ne!(
        api.call(headers, Method::POST, &finish_path, finish.clone())
            .await
            .0,
        200
    );
    let action = format!("history.finish:{id}");
    finish["recoveryDigests"] = json!(["e".repeat(64)]);
    assert_eq!(
        api.call(
            headers,
            Method::POST,
            &finish_path,
            api.command(*actor, &action, finish.clone())
        )
        .await
        .0,
        400
    );
    finish["recoveryDigests"] = json!(["c".repeat(64)]);
    let done = api
        .ok(
            headers,
            Method::POST,
            &finish_path,
            api.command(*actor, &action, finish),
        )
        .await;
    assert_eq!(done["state"], "complete");
    assert_eq!(done["verificationRecoveryDigests"], json!(["c".repeat(64)]));
    let preview = api
        .ok(
            headers,
            Method::POST,
            "/crypto/history-migrations/preview",
            json!({"conversationId":pending_cid}),
        )
        .await;
    let mut fresh = original;
    fresh["requestId"] = json!(Uuid::new_v4());
    fresh["conversationId"] = json!(pending_cid);
    fresh["expectedConversationRevision"] = preview["conversationRevision"].clone();
    fresh["sourceDigest"] = preview["sourceDigest"].clone();
    let started = api
        .ok(
            headers,
            Method::POST,
            "/crypto/history-migrations",
            api.command(*actor, "history.begin", fresh),
        )
        .await;
    assert_eq!(started["state"], "active");
    drop(api);
    f.close().await;
}

#[tokio::test]
async fn legacy_upgrade_preserves_archives_and_requires_independent_one_time_admission() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    let mut tx = f.state.pool.begin().await.unwrap();
    let schema = format!("upgrade_{}", Uuid::new_v4().simple());
    sqlx::raw_sql(&format!(
        "CREATE SCHEMA {schema}; SET LOCAL search_path TO {schema}"
    ))
    .execute(&mut *tx)
    .await
    .unwrap();
    let migrations = crate::db::migrator();
    for migration in migrations.iter().take_while(|m| m.version < 14) {
        sqlx::raw_sql(&migration.sql)
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    let account = Uuid::new_v4();
    let device = Uuid::new_v4().to_string();
    let version = Uuid::new_v4();
    sqlx::query("INSERT INTO accounts(id,name) VALUES($1,'fixture')")
        .bind(account)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO cloud_crypto_backups(account_id,version,algorithm,auth_data) VALUES($1,$2,'v1','{}')").bind(account).bind(version).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO cloud_crypto_recovery VALUES($1,$2,'archived')")
        .bind(account)
        .bind(version.to_string())
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO cloud_crypto_recovery_history VALUES($1,$2,'archived')")
        .bind(account)
        .bind(version.to_string())
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO cloud_crypto_devices(account_id,device_id,device_keys) VALUES($1,$2,$3)",
    )
    .bind(account)
    .bind(&device)
    .bind(json!({"keys":{format!("ed25519:{device}"):"pinned"}}))
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::raw_sql(include_str!("../migrations/0014_device_authority.sql"))
        .execute(&mut *tx)
        .await
        .unwrap();
    let state=sqlx::query("SELECT b.sealed,d.authorized,r.enrollment_key,h.ciphertext FROM cloud_crypto_devices d JOIN cloud_crypto_recovery r USING(account_id) JOIN cloud_crypto_backups b USING(account_id) JOIN cloud_crypto_recovery_history h USING(account_id)").fetch_one(&mut *tx).await.unwrap();
    assert!(state.get::<bool, _>(0));
    assert!(!state.get::<bool, _>(1));
    assert!(state.get::<Option<String>, _>(2).is_none());
    assert_eq!(state.get::<String, _>(3), "archived");
    let sql = include_str!("../../scripts/enroll-legacy-device.sql");
    let start = sql.find("WITH candidate").unwrap();
    let end = start + sql[start..].find(';').unwrap();
    let update = sql[start..end]
        .replace(":'account'", "$1")
        .replace(":'device'", "$2")
        .replace(":'fingerprint'", "$3");
    for (fp, count) in [("unconfirmed", 0), ("pinned", 1), ("pinned", 0)] {
        assert_eq!(
            sqlx::query(&update)
                .bind(account)
                .bind(&device)
                .bind(fp)
                .execute(&mut *tx)
                .await
                .unwrap()
                .rows_affected(),
            count
        );
    }
    tx.rollback().await.unwrap();
    f.close().await;
}
