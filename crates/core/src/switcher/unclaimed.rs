//! The switcher's side of the unclaimed stash ([`crate::credentials`]'
//! `stash` module): listing it, and the two writes the consume gate makes
//! (parking a successor, retiring an entry).

use serde_json::{Map, Value};

use super::{Fault, Switcher};
use crate::Result;

impl Switcher {
    /// Internal safety copies preserved at switch time (diagnostics only).
    ///
    /// Entries are created when a switch displaces live credential bytes it
    /// could not attribute to the outgoing slot, or when the consume gate
    /// could not persist a successor. Only the gate adopts entries (its own,
    /// keyed by `consumedFp`); recovery from anything else is the documented
    /// `cswap login N`. Orphaned entry files are listed too, so
    /// `cswap unclaimed` can show and purge them with the manifest unreadable.
    pub fn list_unclaimed_credentials(&self) -> Map<String, Value> {
        self.store.list_unclaimed_credentials()
    }

    /// Stash a credential; returns the entry id. Fails loudly.
    pub(crate) fn write_unclaimed_credential(
        &self,
        credentials: &str,
        context: Map<String, Value>,
    ) -> Result<String> {
        self.fault(Fault::WriteUnclaimed)?;
        self.store.write_unclaimed_credential(credentials, context)
    }

    /// Delete one stash entry (bytes and manifest row).
    pub(crate) fn remove_unclaimed_credential(&self, entry_id: &str) -> Result<()> {
        self.fault(Fault::RemoveUnclaimed { entry_id })?;
        self.store.remove_unclaimed_credential(entry_id)
    }
}
