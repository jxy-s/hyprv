//! Virtual TPM, state encryption and shielding. Generation 2 VMs only, and only
//! while they are off.

use anyhow::{Context as _, Result};

use super::VmManager;
use super::power::request;
use super::storage::confirm;
use crate::wmi::{Object, Scope};

const TPM: &str = "TpmEnabled";
const ENCRYPTION: &str = "EncryptStateAndVmMigrationTraffic";
const SHIELDING: &str = "ShieldingRequested";

/// Without a key protector Hyper-V returns a 4-byte placeholder; a real one is
/// about 5 KB.
const MIN_KEY_PROTECTOR: usize = 32;

/// `None` means the VM reports no such setting. Generation 1 VMs report `false`
/// even though they can't turn these on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SecurityInfo {
    pub tpm_enabled: Option<bool>,
    pub encrypt_state: Option<bool>,
    pub shielded: Option<bool>,
}

fn untrusted_guardian(hgs: &Scope) -> Result<Object> {
    const FIND: &str = "SELECT * FROM MSFT_HgsGuardian WHERE Name='UntrustedGuardian'";
    if let Some(guardian) = hgs.query_one(FIND)? {
        return Ok(guardian);
    }
    let class = hgs.get("MSFT_HgsGuardian")?;
    let params = class.params("NewByGenerateCertificates")?;
    params.set("Name", "UntrustedGuardian")?;
    params.set("GenerateCertificates", true)?;
    let out = class.call("NewByGenerateCertificates", Some(&params))?;
    if let Some(guardian) = out.get("cmdletOutput")? {
        return Ok(guardian);
    }
    hgs.query_one(FIND)?
        .context("The host's local guardian couldn't be created.")
}

fn generate_key_protector() -> Result<Vec<u8>> {
    let hgs = Scope::connect(r"root\Microsoft\Windows\Hgs")?;
    let guardian = untrusted_guardian(&hgs)?;
    let class = hgs.get("MSFT_HgsKeyProtector")?;
    let params = class.params("NewByGuardians")?;
    params.set("Owner", &guardian)?;
    params.set("AllowUntrustedRoot", true)?;
    class
        .call("NewByGuardians", Some(&params))?
        .get::<Object>("cmdletOutput")?
        .map(|protector| protector.get::<Vec<u8>>("RawData"))
        .transpose()?
        .flatten()
        .filter(|raw| !raw.is_empty())
        .context("Windows returned no key protector.")
}

impl VmManager {
    fn security_settings(&self, guid: &str) -> Result<Option<Object>> {
        // Not a settings component, so there is no association class to name.
        Ok(self
            .realized_vssd(guid)?
            .associated(None, Some("Msvm_SecuritySettingData"))?
            .into_iter()
            .next())
    }

    fn require_security_settings(&self, guid: &str) -> Result<Object> {
        self.security_settings(guid)?
            .context("The virtual machine has no security settings.")
    }

    /// Reads the live settings, not the polled ones.
    pub fn get_vm_security(&self, guid: &str) -> Result<SecurityInfo> {
        let Some(settings) = self.security_settings(guid)? else {
            return Ok(SecurityInfo::default());
        };
        Ok(SecurityInfo {
            tpm_enabled: settings.get(TPM)?,
            encrypt_state: settings.get(ENCRYPTION)?,
            shielded: settings.get(SHIELDING)?,
        })
    }

    /// Hyper-V ignores security changes on a VM without a key protector, so one
    /// owned by the host's local guardian is set when there is none.
    fn ensure_key_protector(&self, service: &Object, guid: &str) -> Result<()> {
        let xml = self.require_security_settings(guid)?.cim_xml()?;
        let params = service.params("GetKeyProtector")?;
        params.set("SecuritySettingData", xml.as_str())?;
        // A failed read must not pass for a missing protector: replacing a real
        // one makes everything it protects unreadable.
        let out = service.call_read_only("GetKeyProtector", Some(&params))?;
        self.finish("read the key protector", &out)?;
        let existing: Vec<u8> = out.get("KeyProtector")?.unwrap_or_default();
        if existing.len() >= MIN_KEY_PROTECTOR {
            return Ok(());
        }
        let protector =
            generate_key_protector().context("Couldn't create a key protector for the VM")?;
        const SET: &str = "set the key protector";
        let params = service.params("SetKeyProtector")?;
        params.set("KeyProtector", protector.as_slice())?;
        params.set("SecuritySettingData", xml)?;
        let out = request(SET, service, "SetKeyProtector", &params)?;
        self.finish(SET, &out)
    }

    /// Writes `changes` in one modify and reads each of them back.
    fn change_security(
        &self,
        guid: &str,
        what: &str,
        needs_protector: bool,
        changes: &[(&str, bool)],
    ) -> Result<()> {
        let service = self.scope()?.instance_of("Msvm_SecurityService")?;
        if needs_protector {
            self.ensure_key_protector(&service, guid)?;
        }
        // Setting a key protector replaces the settings object, so it is read here.
        let settings = self.require_security_settings(guid)?;
        for &(name, value) in changes {
            settings.set(name, value)?;
        }
        let params = service.params("ModifySecuritySettings")?;
        params.set("SecuritySettingData", settings.cim_xml()?)?;
        let out = request(what, &service, "ModifySecuritySettings", &params)?;
        self.finish(what, &out)?;
        confirm(what, || {
            let stored = self.require_security_settings(guid)?;
            for &(name, value) in changes {
                if stored.get::<bool>(name)? != Some(value) {
                    return Ok(false);
                }
            }
            Ok(true)
        })?;
        self.kick_poll();
        Ok(())
    }

    pub fn set_vm_tpm(&self, guid: &str, enabled: bool) -> Result<()> {
        self.change_security(guid, "change the virtual TPM", enabled, &[(TPM, enabled)])
    }

    pub fn set_vm_state_encryption(&self, guid: &str, enabled: bool) -> Result<()> {
        self.change_security(
            guid,
            "change state encryption",
            enabled,
            &[(ENCRYPTION, enabled)],
        )
    }

    /// A shielded VM must also have a TPM and encrypted state, so enabling turns
    /// both on. Disabling leaves them alone.
    pub fn set_vm_shielded(&self, guid: &str, enabled: bool) -> Result<()> {
        let changes: &[(&str, bool)] = if enabled {
            &[(SHIELDING, true), (TPM, true), (ENCRYPTION, true)]
        } else {
            &[(SHIELDING, false)]
        };
        self.change_security(guid, "change shielding", enabled, changes)
    }
}
