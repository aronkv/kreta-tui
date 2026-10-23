use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Local, NaiveDate, Utc};
use reqwest::{Method, RequestBuilder, Response, StatusCode};
use serde_json::{Value, json};
use tokio::sync::{Mutex, OnceCell};

use super::auth::{self, Session};
use super::models::DktKind;
use crate::store;

const API_UA: &str = "hu.ekreta.student/1.0.5/Android/0/0";
/// Shared DKT entry point; `/intezmenyek/bff/url` there returns the institute's own API base.
const DKT_ENTRY: &str = "https://kretadktapi-kk.e-kreta.hu/dktapi";

/// Authenticated client for the student ("ellenőrző") and DKT APIs.
/// Refreshes the access token transparently and persists the new session.
#[derive(Clone)]
pub struct KretaClient {
    http: reqwest::Client,
    session: Arc<Mutex<Session>>,
    dkt: Arc<OnceCell<Dkt>>,
}

/// The institute's DKT API base and the ids the DKT web app sends as headers.
#[derive(Clone)]
struct Dkt {
    base: String,
    institute: String,
    year: String,
}

impl KretaClient {
    pub fn new(session: Session) -> Self {
        Self {
            http: reqwest::Client::builder().user_agent(API_UA).build().expect("http client"),
            session: Arc::new(Mutex::new(session)),
            dkt: Arc::new(OnceCell::new()),
        }
    }

    pub async fn session(&self) -> Session {
        self.session.lock().await.clone()
    }

    async fn token(&self, force_refresh: bool) -> Result<(String, String)> {
        let mut s = self.session.lock().await;
        if force_refresh || s.is_expired() {
            *s = auth::refresh(&s).await?;
            store::save_session(&s)?;
        }
        Ok((s.access_token.clone(), s.institute_code.clone()))
    }

    /// Sends the request `build` makes (given the institute code), retrying once with a fresh token on 401.
    async fn send(&self, build: impl Fn(&str) -> RequestBuilder) -> Result<Response> {
        for attempt in 0..2 {
            let (token, inst) = self.token(attempt > 0).await?;
            let res = build(&inst).bearer_auth(token).send().await?;
            match res.status() {
                s if s.is_success() => return Ok(res),
                StatusCode::UNAUTHORIZED if attempt == 0 => continue,
                s => bail!("{}: HTTP {s}", res.url().path()),
            }
        }
        unreachable!()
    }

    /// GET `https://{institute}.e-kreta.hu/ellenorzo/V3/Sajat/{path}`.
    pub async fn get(&self, path: &str) -> Result<Value> {
        let res =
            self.send(|inst| self.http.get(format!("https://{inst}.e-kreta.hu/ellenorzo/V3/Sajat/{path}"))).await?;
        Ok(res.json().await?)
    }

    pub async fn student(&self) -> Result<Value> {
        self.get("TanuloAdatlap").await
    }
    pub async fn grades(&self) -> Result<Value> {
        self.get("Ertekelesek").await
    }
    pub async fn absences(&self) -> Result<Value> {
        self.get("Mulasztasok").await
    }
    pub async fn exams(&self) -> Result<Value> {
        self.get("BejelentettSzamonkeresek").await
    }
    pub async fn notes(&self) -> Result<Value> {
        self.get("Feljegyzesek").await
    }
    pub async fn homework(&self, from: NaiveDate) -> Result<Value> {
        self.get(&format!("HaziFeladatok?datumTol={}", from.format("%Y-%m-%d"))).await
    }
    /// Lessons between two local dates (inclusive start, exclusive end).
    pub async fn timetable(&self, from: NaiveDate, to: NaiveDate) -> Result<Value> {
        let iso = |d: NaiveDate| {
            let local = d.and_hms_opt(0, 0, 0).unwrap().and_local_timezone(Local).unwrap();
            local.with_timezone(&Utc).format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
        };
        self.get(&format!("OrarendElemek?datumTol={}&datumIg={}", iso(from), iso(to))).await
    }

    // ---- DKT -------------------------------------------------------------

    async fn dkt(&self) -> Result<Dkt> {
        let init = async {
            let res = self.send(|_| self.http.get(format!("{DKT_ENTRY}/intezmenyek/bff/url"))).await?;
            let base: String = res.json().await.context("DKT: váratlan válasz")?;
            let res = self.send(|_| self.http.get(format!("{base}/intezmenyek/felhasznalo/tanulo"))).await?;
            let user: Value = res.json().await?;
            Ok::<_, anyhow::Error>(Dkt { base, institute: user.str_at("intezmenyId"), year: user.str_at("tanevId") })
        };
        self.dkt.get_or_try_init(|| init).await.cloned()
    }

    /// A request to `{DKT base}{path}` with the headers the DKT web app sends.
    async fn dkt_send(&self, method: Method, path: &str, body: Option<&Value>) -> Result<Response> {
        let d = self.dkt().await?;
        self.send(|_| {
            let req = self
                .http
                .request(method.clone(), format!("{}{path}", d.base))
                .header("IntezmenyId", &d.institute)
                .header("TanevId", &d.year);
            match body {
                Some(b) => req.json(b),
                None => req,
            }
        })
        .await
    }

    pub async fn dkt_get(&self, path: &str) -> Result<Value> {
        Ok(self.dkt_send(Method::GET, path, None).await?.json().await?)
    }

    /// The student's submission for a task. The first call creates it ("Megnyitotta"), like opening it on the web.
    pub async fn dkt_submission(&self, kind: DktKind, task: i64) -> Result<Value> {
        self.dkt_get(&format!("/intezmenyek/tanulok/{}/{task}/beadas", kind.segment())).await
    }
    /// Files the teacher attached to a task.
    pub async fn dkt_task_files(&self, kind: DktKind, task: i64) -> Result<Value> {
        self.dkt_get(&format!("/intezmenyek/tanulok/{}/{task}/fajlok", kind.segment())).await
    }
    /// Files the student attached to a submission.
    pub async fn dkt_submission_files(&self, kind: DktKind, submission: i64) -> Result<Value> {
        self.dkt_get(&format!("/intezmenyek/tanulok/{}/beadasok/{submission}/fajlok", kind.segment())).await
    }

    /// Saves the answer text (HTML, as the web editor produces it) without submitting.
    pub async fn dkt_save_text(&self, kind: DktKind, submission: i64, html: &str) -> Result<()> {
        let path = format!("/intezmenyek/tanulok/{}/beadasok/{submission}", kind.segment());
        self.dkt_send(Method::PUT, &path, Some(&json!({ "szoveg": html }))).await?;
        Ok(())
    }

    /// Hands the submission in. The API really does this with a GET.
    pub async fn dkt_submit(&self, kind: DktKind, submission: i64) -> Result<()> {
        let path = format!("/intezmenyek/tanulok/{}/beadasok/{submission}/beadas", kind.segment());
        self.dkt_send(Method::GET, &path, None).await?;
        Ok(())
    }

    /// Uploads a file to temporary storage, then attaches it to the submission.
    pub async fn dkt_attach(&self, kind: DktKind, task: i64, submission: i64, file: &Path) -> Result<()> {
        let d = self.dkt().await?;
        let bytes = std::fs::read(file).with_context(|| format!("nem olvasható: {}", file.display()))?;
        let name = file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let route = format!("DKT/{}/{}/{}/{task}", d.institute, d.year, kind.segment());
        let res = self
            .send(|_| {
                let part = reqwest::multipart::Part::bytes(bytes.clone()).file_name(name.clone());
                let form = reqwest::multipart::Form::new().part("fajl", part).text("Utvonal", route.clone());
                self.http
                    .post(format!("{}/intezmenyek/fajlok/feltoltes/ideiglenes/proxy", d.base))
                    // Forwarded to the file service, which (like files.e-kreta.hu) rejects the app's user agent
                    // with an empty 500.
                    .header(reqwest::header::USER_AGENT, auth::BROWSER_UA)
                    .header("X-version", "3.0")
                    .multipart(form)
            })
            .await?;
        let up: Value = res.json().await.context("feltöltés: váratlan válasz")?;
        let body = json!({ "fajlId": up["fajlId"], "teljesFajlNev": name, "meretInBytes": up["fajlMeretByteLength"] });
        let path = format!("/intezmenyek/tanulok/{}/beadasok/{submission}/fajlok/veglegesites", kind.segment());
        self.dkt_send(Method::POST, &path, Some(&body)).await?;
        Ok(())
    }

    pub async fn dkt_delete_file(&self, kind: DktKind, submission: i64, file: i64) -> Result<()> {
        let path = format!("/intezmenyek/tanulok/{}/beadasok/{submission}/fajlok/{file}", kind.segment());
        self.dkt_send(Method::DELETE, &path, None).await?;
        Ok(())
    }

    /// Downloads a file given its `.../fajlok/{id}` API path (teacher's or own).
    pub async fn dkt_download(&self, file_path: &str) -> Result<Vec<u8>> {
        let link = self.dkt_get(&format!("{file_path}/url")).await?;
        let link = link.as_str().context("letöltés: nincs link a válaszban")?;
        // The link carries a one-time nonce, no token needed; files.e-kreta.hu drops the app's user agent.
        let res = self.http.get(link).header(reqwest::header::USER_AGENT, auth::BROWSER_UA).send().await?;
        if !res.status().is_success() {
            bail!("letöltés: HTTP {}", res.status());
        }
        Ok(res.bytes().await?.to_vec())
    }
}

/// Lenient accessors for the KRÉTA JSON (fields are frequently null or missing).
pub trait JsonExt {
    fn str_at(&self, key: &str) -> String;
    fn path_str(&self, path: &[&str]) -> String;
    fn f64_at(&self, key: &str) -> Option<f64>;
    fn date_at(&self, key: &str) -> Option<DateTime<Local>>;
}

impl JsonExt for Value {
    fn str_at(&self, key: &str) -> String {
        match self.get(key) {
            Some(Value::String(s)) => s.trim().to_owned(),
            Some(Value::Number(n)) => n.to_string(),
            Some(Value::Bool(b)) => b.to_string(),
            _ => String::new(),
        }
    }
    fn path_str(&self, path: &[&str]) -> String {
        let (last, init) = path.split_last().expect("non-empty path");
        init.iter().try_fold(self, |v, k| v.get(k)).map(|v| v.str_at(last)).unwrap_or_default()
    }
    fn f64_at(&self, key: &str) -> Option<f64> {
        self.get(key).and_then(Value::as_f64)
    }
    fn date_at(&self, key: &str) -> Option<DateTime<Local>> {
        parse_date(self.get(key)?.as_str()?)
    }
}

pub fn parse_date(s: &str) -> Option<DateTime<Local>> {
    if let Ok(d) = DateTime::parse_from_rfc3339(s) {
        return Some(d.with_timezone(&Local));
    }
    chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f").ok().map(|n| n.and_utc().with_timezone(&Local))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Read-only DKT calls with the saved session: `cargo test dkt_live -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore]
    async fn dkt_live() {
        let c = KretaClient::new(store::load_session().expect("no saved session"));
        for kind in [DktKind::Homework, DktKind::Classwork] {
            let list = c.dkt_get(&format!("/intezmenyek/tanulok/{}", kind.segment())).await.unwrap();
            let tasks = crate::api::models::dkt_tasks(&list, &Value::Null);
            println!("{kind:?}: {} tasks", tasks.len());
            if let Some(t) = tasks.first() {
                println!("  {:?} {} | {} | {:?} | {}", t.lesson_date, t.subject, t.title, t.deadline, t.status);
                for f in crate::api::models::dkt_files(&c.dkt_task_files(kind, t.id).await.unwrap()) {
                    let path = format!("/intezmenyek/tanulok/{}/{}/fajlok/{}", kind.segment(), t.id, f.id);
                    let bytes = c.dkt_download(&path).await.unwrap();
                    println!("  file {} {:?} -> {} bytes", f.name, f.size, bytes.len());
                }
            }
        }
    }
}
