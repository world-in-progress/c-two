//! The production Server surface only exposes a response pool statistics snapshot.
#![forbid(unsafe_code)]

fn pool_owner(server: &c2_server::Server) {
    let _pool = server.response_pool_for_test();
}

fn main() {}
