//! See `tls_testkit::client`. A program of this package, since cargo builds it
//! with the tests here and says where it is.

fn main() -> anyhow::Result<()> {
    tls_testkit::client::main()
}
