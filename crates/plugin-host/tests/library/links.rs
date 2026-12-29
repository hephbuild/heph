//! A key does not know how heph reached the driver that made the def.

use super::loaded;

#[path = "links/asked.rs"]
mod asked;
#[path = "../../fixture/defines.rs"]
mod defines;

/// Out of the library and linked in. That the pipe link gives the same is a test of its own crate, which
/// asks the same driver the same (`plugin-link-pipe`'s `number1::defs_equal_across_links`).
#[tokio::test(flavor = "multi_thread")]
async fn defs_equal_across_links() {
    let mut loaded = loaded("defines").expect("a plugin");
    let (_, native) = loaded.drivers.pop().expect("its driver");
    let native = asked::asked(&*native).await.expect("the native link's");
    let linked_in = asked::asked(&defines::Defines { entrypoint: true }).await;
    asked::assert_same(&native, &linked_in.expect("the driver's own"));
}
