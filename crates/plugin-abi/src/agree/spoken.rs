//! The protocol numbers of a connection, for people: `heph tool plugin list` prints them. Whether
//! something is there is asked by its feature, never of these.

use super::{Connection, Hello};

/// Which numbers the two sides of a connection speak.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Spoken {
    /// The one in use.
    pub picked: u32,
    /// The lowest and the highest that heph speaks.
    pub heph: (u32, u32),
    /// The same of the plugin.
    pub plugin: (u32, u32),
}

impl Spoken {
    /// Of the connection that the two hellos have led to.
    #[must_use]
    pub fn on(connection: &Connection, heph: &Hello, plugin: &Hello) -> Self {
        Self {
            picked: connection.agreed().number(),
            heph: (heph.min, heph.max),
            plugin: (plugin.min, plugin.max),
        }
    }
}
