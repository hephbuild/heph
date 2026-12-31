//! A key does not depend on how heph reached the driver that made the def.

use super::loaded;

#[path = "links/asked.rs"]
mod asked;
#[path = "../../fixture/defines.rs"]
mod defines;

/// The driver loaded from the library gives the same defs as the driver linked into this test.
#[tokio::test(flavor = "multi_thread")]
async fn defs_equal_across_links() {
    let mut loaded = loaded("defines").expect("a plugin");
    let (_, native) = loaded.drivers.pop().expect("its driver");
    let native = asked::asked(&*native).await.expect("the native link's");
    let linked_in = asked::asked(&defines::Defines).await;
    asked::assert_same(&native, &linked_in.expect("the driver's own"));
}
