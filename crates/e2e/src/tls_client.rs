//! Runs `tls_testkit::client`. The program is in this package because cargo then
//! builds it with the tests and gives them its path.

fn main() -> anyhow::Result<()> {
    tls_testkit::client::main()
}
