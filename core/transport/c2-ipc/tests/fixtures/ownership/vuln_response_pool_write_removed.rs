//! ResponsePool must not expose a raw write lock in production builds.
#![forbid(unsafe_code)]

fn write_guard(pool: &c2_server::ResponsePool) {
    let _guard = pool.write();
}

fn main() {}
