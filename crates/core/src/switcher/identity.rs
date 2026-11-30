//! Identity checks between the live login, a slot's stored identity and an
//! identity the profile oracle resolved: `_live_identity_matches`,
//! `_is_default_login_from_another_profile`,
//! `_resolved_matches_slot_identity`, `_lineage_key`.

use serde_json::Value;

use super::Switcher;
use super::roster::str_field;
use crate::Result;
use crate::oauth::Identity;
use crate::paths::default_global_config_path;

/// A `_probe_verdicts` key: (slot, caller email, stored email, stored org,
/// stored uuid, refresh-lineage fingerprint).
pub type LineageKey = (String, String, String, String, String, String);

impl Switcher {
    /// Whether the live config identity is (email, org_uuid) right now.
    ///
    /// The under-lock TOCTOU re-check shared by the locked refresh and the
    /// rotated-backup resync: a switch or `/login` landing between a caller's
    /// pre-lock read and its lock acquisition changes this identity, and a
    /// mismatch means the live store is no longer the caller's account, so
    /// nothing there is its to adopt, consume or overwrite. Compares the
    /// organization too: two managed slots may share an email across orgs.
    pub fn live_identity_matches(&self, email: &str, org_uuid: &str) -> bool {
        self.get_current_account()
            .is_some_and(|(e, o)| e == email && o == org_uuid)
    }

    /// Whether this slot is the default profile's login while this process
    /// reads another profile (`CLAUDE_CONFIG_DIR`, a session shell).
    ///
    /// Read from the default profile's config on purpose: the identity this
    /// process resolves as current is the other profile's.
    pub fn is_default_login_from_another_profile(&self, email: &str, org_uuid: &str) -> bool {
        let default_config = default_global_config_path(&self.env);
        if self.claude_config_path() == default_config || !default_config.exists() {
            return false;
        }
        let config = self.read_json(&default_config).unwrap_or_default();
        let Some(Value::Object(account)) = config.get("oauthAccount") else {
            return email.is_empty() && org_uuid.is_empty();
        };
        str_field(account, "emailAddress") == email
            && str_field(account, "organizationUuid") == org_uuid
    }

    /// Whether an oracle-resolved identity is this slot's account.
    ///
    /// `resolved` is a profile lookup's result (a non-empty `uuid`; `email`
    /// and `organization_uuid` possibly absent). Uuid-first, like
    /// `_classify_outgoing_credential`: uuids are stable where an email can be
    /// recycled across accounts.
    ///
    /// - `Some(true)`: same account (a uuid match with a compatible org, or,
    ///   when the slot has no stored uuid, an exact (email, org) match with
    ///   the resolved org structurally present). On the latter the resolved
    ///   uuid is recorded, so future verdicts are uuid-positive.
    /// - `Some(false)`: definitively another account (a uuid conflict, a
    ///   matching email under a different org, or a structurally complete
    ///   identity that matches neither). Safe to cache.
    /// - `None`: unverifiable (no stored uuid and too partial an identity to
    ///   condemn or affirm). Treat like a probe failure: never cache it.
    pub fn resolved_matches_slot_identity(
        &self,
        account_num: &str,
        resolved: &Identity,
    ) -> Result<Option<bool>> {
        let own = self.account_identity(account_num)?;
        let own_uuid = str_field(&own, "uuid");
        let own_email = str_field(&own, "email");
        let own_org = str_field(&own, "organizationUuid");
        let r_uuid = resolved.uuid.trim();
        let r_email = resolved.email.as_deref().filter(|e| !e.is_empty());
        let r_org = resolved.organization_uuid.as_deref();
        if !r_uuid.is_empty() && !own_uuid.is_empty() {
            // The uuid is globally unique; the org only corroborates, so a
            // missing org on either side is tolerated.
            return Ok(Some(
                r_uuid == own_uuid
                    && (r_org.is_none_or(str::is_empty)
                        || own_org.is_empty()
                        || r_org == Some(own_org)),
            ));
        }
        // The slot predates uuid tracking (an add-token placeholder). Email
        // alone cannot affirm ownership: the same email exists across
        // personal and org accounts. A missing resolved org is
        // indistinguishable from a personal account, so it is unverifiable.
        if let Some(email) = r_email
            && email == own_email
        {
            let Some(org) = r_org else {
                return Ok(None);
            };
            if org == own_org {
                let (own_email, own_org) = (own_email.to_owned(), own_org.to_owned());
                self.backfill_account_uuid(account_num, r_uuid, Some(&own_email), Some(&own_org))?;
                return Ok(Some(true));
            }
            return Ok(Some(false));
        }
        if r_email.is_some() && r_org.is_some() {
            return Ok(Some(false));
        }
        Ok(None)
    }

    /// The `_probe_verdicts` key for a credential lineage, bound to the
    /// caller's account email AND the slot's full stored identity (email,
    /// org, uuid).
    ///
    /// A slot re-created for a different account (same number, same email
    /// across orgs, even an add-token record whose stored email changed while
    /// org and uuid stayed blank) must not inherit its predecessor's
    /// verdicts: any differing component makes the lookup miss, and a miss
    /// re-probes. Built fresh at every consult; slot mutations hold the
    /// account lock, so a consult under that lock also revalidates the
    /// identity the verdict was issued against.
    ///
    /// An accepted limit of the identity model: a uuid-less, org-less record
    /// removed and re-added with the SAME email is indistinguishable from its
    /// predecessor. The (email, org) composite is identity for such records
    /// throughout the codebase, so a generation counter would add state
    /// without adding evidence.
    pub fn lineage_key(
        &self,
        account_num: &str,
        email: &str,
        fingerprint: &str,
    ) -> Result<LineageKey> {
        let own = self.account_identity(account_num)?;
        Ok((
            account_num.to_owned(),
            email.to_owned(),
            str_field(&own, "email").to_owned(),
            str_field(&own, "organizationUuid").to_owned(),
            str_field(&own, "uuid").to_owned(),
            fingerprint.to_owned(),
        ))
    }
}
