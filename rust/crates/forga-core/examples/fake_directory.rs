//! Starts the fake directory server (see `tests/support/fake_directory.rs`) and prints its address; the
//! integration tests of the server use it as an Active Directory. `fake_directory [port]`.

#[path = "../tests/support/fake_directory.rs"]
mod fake_directory;

#[tokio::main]
async fn main() {
    let (addr, _stats) = fake_directory::start(None).await;
    println!("ready ldap://{addr}");
    // The directory runs until the process is stopped.
    std::future::pending::<()>().await;
}
