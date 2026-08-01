use std::{env, io, net::SocketAddr};

use axum::Router;
use tokio::net::TcpListener;
use tower_http::services::ServeDir;

#[tokio::main]
async fn main() -> io::Result<()> {
    let address = env::var("BIND")
        .unwrap_or_else(|_| "0.0.0.0:8080".into())
        .parse::<SocketAddr>()
        .expect("BIND must be an IP address and port, for example 0.0.0.0:8080");
    let public_dir = env::var("PUBLIC_DIR").unwrap_or_else(|_| "public".into());
    let app = Router::new()
        .fallback_service(ServeDir::new(public_dir).append_index_html_on_directories(true));
    let listener = TcpListener::bind(address).await?;
    println!("Ferris Reader website listening on http://{address}");
    axum::serve(listener, app).await
}
