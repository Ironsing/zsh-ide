mod analysis;
mod diagnostics;
mod documents;
mod folding;
mod paths;
mod references;
mod server;
mod symbols;
mod workspace;

use tower_lsp_server::{LspService, Server as LspServer};

use crate::server::Server;

#[tokio::main]
async fn main() {
    let stdin = tokio::io::stdin();
    let stdout = tokio::io::stdout();

    let (service, socket) = LspService::new(Server::with_client);
    LspServer::new(stdin, stdout, socket).serve(service).await;
}
