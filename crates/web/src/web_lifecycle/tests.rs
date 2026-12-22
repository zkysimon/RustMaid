use super::*;

use axum::routing::get;
use std::{sync::Arc, time::Duration};
use tokio::sync::Notify;

#[tokio::test]
async fn stop_releases_the_port_before_an_admitted_request_finishes() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let entered = Arc::new(Notify::new());
        let resume = Arc::new(Notify::new());
        let routes = Router::new()
            .route(
                "/hold",
                get({
                    let entered = entered.clone();
                    let resume = resume.clone();
                    move || async move {
                        entered.notify_one();
                        resume.notified().await;
                        "complete"
                    }
                }),
            )
            .route("/ready", get(|| async { "ready" }));
        let mut console = ConsoleListener::new(listener, routes).unwrap();
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let old = tokio::spawn(http.get(format!("http://{address}/hold")).send());
        entered.notified().await;

        console.stop().await;
        console.stop().await;
        // An unrelated listener owns this port now. A failed start must not
        // adopt that listener or hide the bind failure.
        let occupied = TcpListener::bind(address).await.unwrap();
        assert_eq!(
            console.start().await.unwrap_err().kind(),
            io::ErrorKind::AddrInUse
        );
        drop(occupied);
        console.start().await.unwrap();
        console.start().await.unwrap();
        let ready = http
            .get(format!("http://{address}/ready"))
            .send()
            .await
            .unwrap();
        assert_eq!(ready.text().await.unwrap(), "ready");
        assert!(!old.is_finished());
        let ending = tokio::spawn(console.shutdown());
        resume.notify_one();
        assert_eq!(
            old.await.unwrap().unwrap().text().await.unwrap(),
            "complete"
        );
        ending.await.unwrap().unwrap();
        assert!(TcpListener::bind(address).await.is_ok());
    })
    .await
    .expect("configured listener or HTTP request failed to drain");
}
