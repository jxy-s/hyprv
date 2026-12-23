//! Virtual switches and network adapters.

use anyhow::{Context, Result, bail};
use windows::core::GUID;

use super::VmManager;
use super::storage::{READ_BACK, confirm, first, poll, present, text};
use crate::model::{NicAdvancedFeatures, NicOffloadFeatures, VlanConfig};
use crate::wmi::{Object, quote};

const PORT: &str = "Msvm_SyntheticEthernetPortSettingData";
/// Connects a port to a switch, and carries the per-NIC feature settings.
const CONNECTION: &str = "Msvm_EthernetPortAllocationSettingData";
const VLAN: &str = "Msvm_EthernetSwitchPortVlanSettingData";
const SECURITY: &str = "Msvm_EthernetSwitchPortSecuritySettingData";
const BANDWIDTH: &str = "Msvm_EthernetSwitchPortBandwidthSettingData";
const OFFLOAD: &str = "Msvm_EthernetSwitchPortOffloadSettingData";

const ENABLED: u16 = 2;
const DISABLED: u16 = 3;

/// VLAN `OperationMode`.
const ACCESS: u16 = 1;
const TRUNK: u16 = 2;
const PRIVATE: u16 = 3;
/// `PvlanMode` that uses the secondary list rather than a single ID.
const PROMISCUOUS: u8 = 3;

fn point_at_switch(connection: &Object, switch_path: Option<&str>) -> Result<()> {
    match switch_path {
        Some(path) => {
            connection.set("HostResource", &[path])?;
            connection.set("EnabledState", ENABLED)
        }
        None => {
            // A running VM rejects an empty array when the adapter is added.
            connection.set("HostResource", &[""])?;
            connection.set("EnabledState", DISABLED)
        }
    }
}

fn points_at_switch(connection: &Object, switch_path: Option<&str>) -> Result<bool> {
    let state: u16 = connection.get("EnabledState")?.unwrap_or(0);
    let host = first(connection, "HostResource")?;
    Ok(match switch_path {
        Some(path) => state == ENABLED && host.eq_ignore_ascii_case(path),
        None => state == DISABLED && host.is_empty(),
    })
}

/// Clears whatever the mode does not use, so a mode switch leaves nothing stale.
fn write_vlan(vlan: &Object, config: &VlanConfig) -> Result<()> {
    let only = |mode, id| if config.mode == mode { id } else { 0u16 };
    let list = |mode, ids| -> &[u16] { if config.mode == mode { ids } else { &[] } };
    vlan.set("OperationMode", u32::from(config.mode))?;
    vlan.set("AccessVlanId", only(ACCESS, config.access_vlan_id))?;
    vlan.set("NativeVlanId", only(TRUNK, config.native_vlan_id))?;
    vlan.set("TrunkVlanIdArray", list(TRUNK, &config.trunk_vlan_list))?;
    vlan.set("PrimaryVlanId", only(PRIVATE, config.primary_vlan_id))?;
    vlan.set("SecondaryVlanId", only(PRIVATE, config.secondary_vlan_id))?;
    vlan.set(
        "PvlanMode",
        u32::from(only(PRIVATE, config.pvlan_mode.into())),
    )?;
    vlan.set(
        "SecondaryVlanIdArray",
        list(PRIVATE, &config.secondary_vlan_list),
    )
}

fn has_vlan(vlan: &Object, config: &VlanConfig) -> Result<bool> {
    let id = |name| -> Result<u16> { Ok(vlan.get(name)?.unwrap_or(0)) };
    let same_ids = |name, wanted: &[u16]| -> Result<bool> {
        let sorted = |mut ids: Vec<u16>| {
            ids.sort_unstable();
            ids.dedup();
            ids
        };
        Ok(sorted(vlan.get(name)?.unwrap_or_default()) == sorted(wanted.to_vec()))
    };
    if vlan.get::<u32>("OperationMode")? != Some(config.mode.into()) {
        return Ok(false);
    }
    Ok(match config.mode {
        ACCESS => id("AccessVlanId")? == config.access_vlan_id,
        TRUNK => {
            id("NativeVlanId")? == config.native_vlan_id
                && same_ids("TrunkVlanIdArray", &config.trunk_vlan_list)?
        }
        PRIVATE => {
            id("PrimaryVlanId")? == config.primary_vlan_id
                && vlan.get::<u32>("PvlanMode")? == Some(config.pvlan_mode.into())
                && if config.pvlan_mode == PROMISCUOUS {
                    same_ids("SecondaryVlanIdArray", &config.secondary_vlan_list)?
                } else {
                    id("SecondaryVlanId")? == config.secondary_vlan_id
                }
        }
        _ => true,
    })
}

impl VmManager {
    pub fn get_virtual_switches(&self) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for switch in self
            .scope()?
            .query("SELECT * FROM Msvm_VirtualEthernetSwitch")?
        {
            names.extend(switch.get::<String>("ElementName")?);
        }
        Ok(names)
    }

    fn switch_path(&self, name: &str) -> Result<String> {
        self.scope()?
            .query_one(&format!(
                "SELECT * FROM Msvm_VirtualEthernetSwitch WHERE ElementName={}",
                quote(name)
            ))?
            .with_context(|| format!("The virtual switch \"{name}\" does not exist."))?
            .path()
    }

    /// The NIC's object of `class`. Every one of them carries both GUIDs in its
    /// `InstanceID`.
    fn find_nic_setting(&self, class: &str, vm: &str, nic: &str) -> Result<Option<Object>> {
        // An empty GUID would match some other adapter.
        if vm.is_empty() || nic.is_empty() {
            bail!("No network adapter was given.");
        }
        self.scope()?.query_one(&format!(
            "SELECT * FROM {class} WHERE InstanceID LIKE {}",
            quote(&format!("Microsoft:{vm}%{nic}%"))
        ))
    }

    fn nic_setting(&self, class: &str, vm: &str, nic: &str) -> Result<Object> {
        self.find_nic_setting(class, vm, nic)?
            .context("The network adapter no longer exists.")
    }

    fn edit_nic(
        &self,
        what: &str,
        class: &str,
        (vm, nic): (&str, &str),
        write: impl FnOnce(&Object) -> Result<()>,
        applied: impl Fn(&Object) -> Result<bool>,
    ) -> Result<()> {
        let object = self.nic_setting(class, vm, nic)?;
        write(&object)?;
        self.modify_resource(what, &object)?;
        confirm(what, || applied(&self.nic_setting(class, vm, nic)?))?;
        self.kick_poll();
        Ok(())
    }

    /// Edits the NIC's feature setting of `class`, adding one if it has none.
    fn edit_nic_feature(
        &self,
        what: &str,
        class: &str,
        (vm, nic): (&str, &str),
        write: impl FnOnce(&Object) -> Result<()>,
        applied: impl Fn(&Object) -> Result<bool>,
    ) -> Result<()> {
        if let Some(feature) = self.find_nic_setting(class, vm, nic)? {
            write(&feature)?;
            self.call_service(what, "ModifyFeatureSettings", |params| {
                params.set("FeatureSettings", &[feature.cim_xml()?])
            })?;
        } else {
            let connection = self.nic_setting(CONNECTION, vm, nic)?;
            let feature = self.default_template(class, None)?;
            write(&feature)?;
            self.call_service(what, "AddFeatureSettings", |params| {
                params.set("AffectedConfiguration", connection.path()?)?;
                params.set("FeatureSettings", &[feature.cim_xml()?])
            })?;
        }
        confirm(what, || {
            self.find_nic_setting(class, vm, nic)?
                .map_or(Ok(false), |feature| applied(&feature))
        })?;
        self.kick_poll();
        Ok(())
    }

    /// Adds a synthetic adapter, connected to `switch_name` if given. Hot-add
    /// needs a running generation 2 VM.
    pub fn add_network_adapter(&self, vm_guid: &str, switch_name: Option<&str>) -> Result<()> {
        const WHAT: &str = "add the network adapter";
        let switch = present(switch_name)
            .map(|name| self.switch_path(name))
            .transpose()?;
        let vssd = self.realized_vssd(vm_guid)?;

        // The add returns embedded XML, so the port is found by an ID chosen here.
        // Hyper-V adds a second ID and picks the MAC address itself.
        let id = format!("{{{:?}}}", GUID::new()?);
        let port = self.default_template(PORT, None)?;
        port.set("ElementName", "Network Adapter")?;
        port.set("VirtualSystemIdentifiers", &[id.as_str()])?;
        self.add_resource(WHAT, &vssd, &port)?;

        let port_ref = poll(READ_BACK, || {
            for port in self.settings_of(PORT, vm_guid)? {
                let ids: Vec<String> = port.get("VirtualSystemIdentifiers")?.unwrap_or_default();
                if ids.iter().any(|i| i.eq_ignore_ascii_case(&id)) {
                    return port.path().map(Some);
                }
            }
            Ok(None)
        })?
        .context("Couldn't add the network adapter. Hyper-V did not add it.")?;

        let connected = self.add_connection(WHAT, vm_guid, &vssd, &port_ref, switch.as_deref());
        // A port without a connection can never be given a switch.
        if connected.is_err()
            && let Err(e) = self.remove_resource("remove the incomplete adapter", &port_ref)
        {
            crate::log!("[vmm] add_network_adapter left an incomplete adapter: {e:#}");
        }
        self.kick_poll();
        connected
    }

    fn add_connection(
        &self,
        what: &str,
        vm_guid: &str,
        vssd: &Object,
        port_ref: &str,
        switch_path: Option<&str>,
    ) -> Result<()> {
        let connection = self.default_template(CONNECTION, None)?;
        connection.set("Parent", port_ref)?;
        point_at_switch(&connection, switch_path)?;
        self.add_resource(what, vssd, &connection)?;
        confirm(what, || {
            for connection in self.settings_of(CONNECTION, vm_guid)? {
                if text(&connection, "Parent")? == port_ref {
                    return points_at_switch(&connection, switch_path);
                }
            }
            Ok(false)
        })
    }

    /// Hot-remove needs a running generation 2 VM.
    pub fn remove_network_adapter(&self, vm_guid: &str, nic_guid: &str) -> Result<()> {
        const WHAT: &str = "remove the network adapter";
        let port = self.nic_setting(PORT, vm_guid, nic_guid)?.path()?;
        let connection = match self.find_nic_setting(CONNECTION, vm_guid, nic_guid)? {
            Some(connection) => {
                self.remove_and_confirm(WHAT, CONNECTION, vm_guid, &connection.path()?)
            }
            None => Ok(()),
        };
        let port = self.remove_and_confirm(WHAT, PORT, vm_guid, &port);
        self.kick_poll();
        connection.and(port)
    }

    /// Connects the adapter to a switch, or disconnects it. Works in any state.
    pub fn set_network_adapter_switch(
        &self,
        vm_guid: &str,
        nic_guid: &str,
        switch_name: Option<&str>,
    ) -> Result<()> {
        let switch = present(switch_name)
            .map(|name| self.switch_path(name))
            .transpose()?;
        let switch = switch.as_deref();
        self.edit_nic(
            "change the virtual switch",
            CONNECTION,
            (vm_guid, nic_guid),
            |c| point_at_switch(c, switch),
            |c| points_at_switch(c, switch),
        )
    }

    /// `static_mac` is twelve hex digits, ignored when `dynamic`.
    pub fn set_network_adapter_mac(
        &self,
        vm_guid: &str,
        nic_guid: &str,
        dynamic: bool,
        static_mac: &str,
    ) -> Result<()> {
        // An empty address asks for one from the host's pool; zeros are rejected.
        let mac = if dynamic { "" } else { static_mac };
        if !dynamic && (mac.len() != 12 || !mac.bytes().all(|b| b.is_ascii_hexdigit())) {
            bail!("A MAC address is twelve hexadecimal digits.");
        }
        self.edit_nic(
            "change the MAC address",
            PORT,
            (vm_guid, nic_guid),
            |port| {
                port.set("Address", mac)?;
                port.set("StaticMacAddress", !dynamic)
            },
            |port| {
                Ok(port.get("StaticMacAddress")? == Some(!dynamic)
                    && (dynamic || text(port, "Address")?.eq_ignore_ascii_case(mac)))
            },
        )
    }

    /// Whether a cluster moves the VM when this adapter loses its network.
    pub fn set_network_adapter_protected_network(
        &self,
        vm_guid: &str,
        nic_guid: &str,
        cluster_monitored: bool,
    ) -> Result<()> {
        self.edit_nic(
            "change protected network",
            PORT,
            (vm_guid, nic_guid),
            |port| port.set("ClusterMonitored", cluster_monitored),
            |port| Ok(port.get("ClusterMonitored")? == Some(cluster_monitored)),
        )
    }

    pub fn set_network_adapter_device_naming(
        &self,
        vm_guid: &str,
        nic_guid: &str,
        enabled: bool,
    ) -> Result<()> {
        self.edit_nic(
            "change device naming",
            PORT,
            (vm_guid, nic_guid),
            |port| port.set("DeviceNamingEnabled", enabled),
            |port| Ok(port.get("DeviceNamingEnabled")? == Some(enabled)),
        )
    }

    /// Mode 0 untags the adapter. Works in any state.
    pub fn set_network_adapter_vlan(
        &self,
        vm_guid: &str,
        nic_guid: &str,
        config: &VlanConfig,
    ) -> Result<()> {
        const WHAT: &str = "change the VLAN";
        if config.mode != 0 {
            return self.edit_nic_feature(
                WHAT,
                VLAN,
                (vm_guid, nic_guid),
                |vlan| write_vlan(vlan, config),
                |vlan| has_vlan(vlan, config),
            );
        }
        let Some(vlan) = self.find_nic_setting(VLAN, vm_guid, nic_guid)? else {
            return Ok(());
        };
        self.call_service(WHAT, "RemoveFeatureSettings", |params| {
            params.set("FeatureSettings", &[vlan.path()?])
        })?;
        confirm(WHAT, || {
            Ok(self.find_nic_setting(VLAN, vm_guid, nic_guid)?.is_none())
        })?;
        self.kick_poll();
        Ok(())
    }

    /// Works in any state.
    pub fn set_network_adapter_advanced(
        &self,
        vm_guid: &str,
        nic_guid: &str,
        features: &NicAdvancedFeatures,
    ) -> Result<()> {
        let flags = [
            ("AllowMacSpoofing", features.mac_spoofing),
            ("EnableDhcpGuard", features.dhcp_guard),
            ("EnableRouterGuard", features.router_guard),
            ("AllowTeaming", features.nic_teaming),
            ("AllowIeeePriorityTag", features.ieee_priority_tag),
        ];
        self.edit_nic_feature(
            "change the advanced network features",
            SECURITY,
            (vm_guid, nic_guid),
            |security| {
                for (name, on) in flags {
                    security.set(name, on)?;
                }
                security.set("MonitorMode", features.port_mirroring)
            },
            |security| {
                for (name, on) in flags {
                    if security.get(name)? != Some(on) {
                        return Ok(false);
                    }
                }
                Ok(security.get("MonitorMode")? == Some(features.port_mirroring))
            },
        )
    }

    /// Bits per second; 0 means none. A minimum needs a switch in absolute
    /// bandwidth mode. Works in any state.
    pub fn set_network_adapter_bandwidth(
        &self,
        vm_guid: &str,
        nic_guid: &str,
        max_bps: u64,
        min_bps: u64,
    ) -> Result<()> {
        self.edit_nic_feature(
            "change the bandwidth limits",
            BANDWIDTH,
            (vm_guid, nic_guid),
            |bandwidth| {
                bandwidth.set("Limit", max_bps)?;
                bandwidth.set("Reservation", min_bps)
            },
            |bandwidth| {
                Ok(bandwidth.get("Limit")? == Some(max_bps)
                    && bandwidth.get("Reservation")? == Some(min_bps))
            },
        )
    }

    /// Works in any state.
    pub fn set_network_adapter_offload(
        &self,
        vm_guid: &str,
        nic_guid: &str,
        features: &NicOffloadFeatures,
    ) -> Result<()> {
        let weight = |on| if on { 100u32 } else { 0 };
        let security_associations = if features.ipsec_offload {
            features.ipsec_offload_max_sa
        } else {
            0
        };
        let values = [
            ("VMQOffloadWeight", weight(features.vmq)),
            ("IOVOffloadWeight", weight(features.sriov)),
            ("IPSecOffloadLimit", security_associations),
        ];
        self.edit_nic_feature(
            "change hardware acceleration",
            OFFLOAD,
            (vm_guid, nic_guid),
            |offload| {
                for (name, value) in values {
                    offload.set(name, value)?;
                }
                Ok(())
            },
            |offload| {
                for (name, value) in values {
                    if offload.get(name)? != Some(value) {
                        return Ok(false);
                    }
                }
                Ok(true)
            },
        )
    }
}
