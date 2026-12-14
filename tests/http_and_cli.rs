use serde_json::{json, Map, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn records(path: &str) -> Vec<Value> {
    let mut r = csv::ReaderBuilder::new()
        .delimiter(b';')
        .from_path(path)
        .unwrap();
    let headers = r.headers().unwrap().clone();
    r.records()
        .map(|r| {
            Value::Object(
                headers
                    .iter()
                    .zip(r.unwrap().iter())
                    .map(|(k, v)| (k.into(), Value::String(v.into())))
                    .collect::<Map<_, _>>(),
            )
        })
        .collect()
}
struct Server {
    child: Child,
    addr: String,
}
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
impl Server {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        drop(listener);
        let child = Command::new(env!("CARGO_BIN_EXE_cfcalc-api"))
            .env("CFCALC_ADDR", &addr)
            .env("CFCALC_THREADS", "2")
            .env("CFCALC_INDICATORS", "CBKEY1M=data/cbkey1m.csv")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let server = Self { child, addr };
        let start = Instant::now();
        while TcpStream::connect(&server.addr).is_err() {
            assert!(start.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(20));
        }
        server
    }
    fn request(&self, method: &str, path: &str, body: Value) -> (u16, Value) {
        let body = body.to_string();
        let mut stream = TcpStream::connect(&self.addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        write!(stream,"{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        let (headers, body) = response.split_once("\r\n\r\n").unwrap();
        let status = headers.split_whitespace().nth(1).unwrap().parse().unwrap();
        (
            status,
            serde_json::from_str(body).unwrap_or_else(|e| panic!("HTTP {status}: {e}: {body}")),
        )
    }
}
fn curves() -> Value {
    json!([{"scenario":"BASE","curve_date":"2022-08-31","currency":"RUB","points":[{"tenor_days":365,"zero_rate_percent":8.0}]}])
}

#[test]
fn actual_http_endpoints_isolate_errors_report_warnings_and_agree_on_npv() {
    let server = Server::start();
    assert_eq!(server.request("GET", "/api/v1/health", Value::Null).0, 200);
    let all = records("data/prepayments_deals.csv");
    let mut good = all[0].clone();
    good["accrued_interest"] = json!(-100.0);
    let mut bad = all[1].clone();
    bad["current_principal_amt"] = json!("bad");
    let records = vec![good, bad];
    let (status, response) = server.request(
        "POST",
        "/api/v1/valuations",
        json!({"deals":records,"curves":curves(),"include_cashflows":true}),
    );
    assert_eq!(status, 200, "{response}");
    assert_eq!(response["rejected_total"], 1);
    assert_eq!(response["deals"].as_array().unwrap().len(), 1);
    assert!(response["deals"][0]["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|w| w["code"] == "accrued_interest_reset"));
    let npv = response["scenarios"][0]["total"]["npv"].as_f64().unwrap();
    assert!(npv.is_finite());
    let (status, created) = server.request("POST", "/api/v1/portfolios", json!({}));
    assert_eq!(status, 201);
    let id = created["id"].as_str().unwrap();
    let (status, upload) = server.request(
        "POST",
        &format!("/api/v1/portfolios/{id}/deals"),
        json!({"deals":records}),
    );
    assert_eq!(status, 200);
    assert_eq!(upload["accepted"], 1);
    assert_eq!(upload["rejected_total"], 1);
    assert!(upload["warnings_total"].as_u64().unwrap() > 0);
    let (status, sealed) =
        server.request("POST", &format!("/api/v1/portfolios/{id}/seal"), json!({}));
    assert_eq!(status, 200, "{sealed}");
    assert_eq!(sealed["valid"], 1);
    let (status, valued) = server.request(
        "POST",
        &format!("/api/v1/portfolios/{id}/valuations"),
        json!({"as_of":"2022-08-31","curve_sets":[{"name":"test","curves":[{"scenario":"BASE","currency":"RUB","points":[{"tenor_days":365,"zero_rate_percent":8.0}]}]}]}),
    );
    assert_eq!(status, 200, "{valued}");
    let got = valued["sets"][0]["npv"]["BASE"].as_f64().unwrap();
    assert!((got - npv).abs() < npv.abs() * 1e-10);
}

#[test]
fn original_data_is_rejected_consistently_by_both_http_paths() {
    let server = Server::start();
    let all = records("data/deals.csv");
    let (status,response)=server.request("POST","/api/v1/valuations",json!({"deals":all,"curves":[
        {"scenario":"BASE","curve_date":"2022-08-31","currency":"RUB","points":[{"tenor_days":365,"zero_rate_percent":8.0}]},
        {"scenario":"BASE","curve_date":"2022-08-31","currency":"USD","points":[{"tenor_days":365,"zero_rate_percent":4.0}]}
    ]}));
    assert_eq!(status, 200, "{response}");
    assert_eq!(response["rejected_total"], 27);
    assert_eq!(response["scenarios"][0]["failed"], 27);
    assert_eq!(response["deals"].as_array().unwrap().len(), 28);
    let (_, created) = server.request("POST", "/api/v1/portfolios", json!({}));
    let id = created["id"].as_str().unwrap();
    let (status, upload) = server.request(
        "POST",
        &format!("/api/v1/portfolios/{id}/deals"),
        json!({"deals":all}),
    );
    assert_eq!(status, 200);
    assert_eq!(upload["accepted"], 28);
    assert_eq!(upload["rejected_total"], 27);
}

#[test]
fn cli_finishes_valid_rows_after_a_bad_row_and_exports_new_components() {
    let directory = std::env::temp_dir().join(format!("cashflow-cli-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let mut reader = csv::ReaderBuilder::new()
        .delimiter(b';')
        .from_path("data/prepayments_deals.csv")
        .unwrap();
    let headers = reader.headers().unwrap().clone();
    let mut rows: Vec<Vec<String>> = reader
        .records()
        .take(3)
        .map(|r| r.unwrap().iter().map(String::from).collect())
        .collect();
    let amount = headers
        .iter()
        .position(|c| c == "current_principal_amt")
        .unwrap();
    rows[1][amount] = "bad".into();
    let input = directory.join("input.csv");
    let mut w = csv::WriterBuilder::new()
        .delimiter(b';')
        .from_path(&input)
        .unwrap();
    w.write_record(&headers).unwrap();
    for r in rows {
        w.write_record(r).unwrap();
    }
    w.flush().unwrap();
    let flows = directory.join("flows.csv");
    let summary = directory.join("summary.csv");
    let output = Command::new(env!("CARGO_BIN_EXE_cfcalc"))
        .args([
            "--deals",
            input.to_str().unwrap(),
            "--discount-curve",
            "data/demo_curves.csv",
            "--out",
            flows.to_str().unwrap(),
            "--summary",
            summary.to_str().unwrap(),
            "--chunk-size",
            "2",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("ok: 2  errors: 1"), "{stderr}");
    let mut r = csv::ReaderBuilder::new()
        .delimiter(b';')
        .from_path(summary)
        .unwrap();
    let headers = r.headers().unwrap().clone();
    assert!(headers.iter().any(|c| c == "prepayment"));
    assert_eq!(r.records().count(), 3);
    let text = std::fs::read_to_string(flows).unwrap();
    assert!(text.contains("PREPAYMENT"));
    std::fs::remove_dir_all(directory).unwrap();
}
