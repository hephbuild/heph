//! A key does not know how heph reached the driver that made the def.

use super::loaded;

#[path = "links/asked.rs"]
mod asked;
#[path = "../../fixture/defines.rs"]
mod defines;

/// Out of the library and linked in.
#[tokio::test(flavor = "multi_thread")]
async fn defs_equal_across_links() {
    let mut loaded = loaded("defines").expect("a plugin");
    let (_, native) = loaded.drivers.pop().expect("its driver");
    let native = asked::asked(&*native).await.expect("the native link's");
    let linked_in = asked::asked(&defines::Defines).await;
    asked::assert_same(&native, &linked_in.expect("the driver's own"));
}
