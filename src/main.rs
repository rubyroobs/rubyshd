mod config;
mod context;
mod files;
mod md2gemtext;
mod protocol;
mod request;
mod response;
mod router;
mod templates;
mod tls;

use crate::protocol::Protocol;
use config::Config;
use context::ServerContext;
use log::{debug, error, info};
use router::route_request;
use std::io;
use std::sync::Arc;
use tokio::io::{copy, sink, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

#[cfg(target_os = "openbsd")]
use priv_sep::{unveil_no_more, Permissions, Promise, Promises};

#[cfg(target_os = "openbsd")]
pub fn setup_pledge_and_unveil(server_config: &Config) {
    debug!("openbsd, calling pledge and unveil");

    Promises::new([
        Promise::Stdio,
        Promise::Rpath,
        Promise::Dns,
        Promise::Inet,
        Promise::Unix,
        Promise::Unveil,
    ])
    .pledge()
    .expect("could not pledge required promises");

    Permissions::READ
        .unveil("/dev/urandom")
        .expect("could not unveil urandom");

    let read_execute = Permissions::READ | Permissions::EXECUTE;
    read_execute
        .unveil(server_config.public_root_path())
        .expect("could not unveil public docs folder");
    read_execute
        .unveil(server_config.partials_path())
        .expect("could not unveil template partials folder");
    read_execute
        .unveil(server_config.errdocs_path())
        .expect("could not unveil error docs folder");
    read_execute
        .unveil(server_config.data_path())
        .expect("could not unveil data folder");
    Permissions::READ
        .unveil(server_config.tls_client_ca_certificate_pem_filename())
        .expect("could not unveil TLS CA certificate");
    Permissions::READ
        .unveil(server_config.tls_server_certificate_pem_filename())
        .expect("could not unveil TLS server certificate");
    Permissions::READ
        .unveil(server_config.tls_server_private_key_pem_filename())
        .expect("could not unveil TLS server private key");

    unveil_no_more().expect("could not lock unveil configuration");
}

#[cfg(not(target_os = "openbsd"))]
pub fn setup_pledge_and_unveil(_: &Config) {
    debug!("not openbsd. :(");
}

#[tokio::main]
async fn main() -> io::Result<()> {
    env_logger::init();

    let server_context = Arc::new(ServerContext::new_with_config(Config::new_from_env()));

    info!(
        "Starting server with config: {:#?}",
        server_context.config()
    );

    debug!("Page Metatadata: {:#?}", server_context.get_page_metadata());

    setup_pledge_and_unveil(server_context.config());

    let tls_config = tls::make_config(&server_context.config());

    let acceptor = TlsAcceptor::from(tls_config);

    let listener = TcpListener::bind(server_context.config().tls_listen_bind()).await?;

    loop {
        let (stream, peer_addr) = listener.accept().await?;
        let acceptor = acceptor.clone();
        let server_context = server_context.clone();

        let fut = async move {
            let mut stream = acceptor.accept(stream).await?;

            let client_certificate_details =
                tls::extract_client_certificate_details_from_stream(&stream);

            let mut buf = vec![0u8; server_context.config().max_request_header_size()];
            if stream.read(&mut buf[..]).await? == server_context.config().max_request_header_size()
            {
                error!("Request from {}: request bigger than max size", peer_addr);
                return Err(io::Error::new(
                    io::ErrorKind::Other,
                    "request bigger than max size",
                ));
            }

            let request = Protocol::parse_req_buf(
                server_context,
                peer_addr,
                &client_certificate_details,
                &buf,
                &mut stream,
            )
            .await;

            match request {
                Ok(mut request) => {
                    let response = route_request(&mut request);

                    request
                        .protocol()
                        .write_response(response, &mut stream)
                        .await?;
                }
                Err(err) => {
                    error!("ERROR [{} ->] msg = {}", peer_addr, err);
                }
            }

            stream.shutdown().await?;

            let mut output = sink();
            copy(&mut stream, &mut output).await?;

            Ok(()) as io::Result<()>
        };

        tokio::spawn(async move {
            if let Err(err) = fut.await {
                eprintln!("{:?}", err);
            }
        });
    }
}
