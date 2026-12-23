//! One card per network adapter.

use gpui_kit::{
    component::{Disableable as _, h_flex, v_flex},
    prelude::*,
    *,
};
use hyprv_core::model::{NetworkAdapter, NicAdvancedFeatures, VlanConfig};

use super::{
    VmSettings,
    controls::{Number, button, card, checkbox, heading, hint, line},
    form::{format_mac, format_vlans, parse_mac, parse_vlans},
    storage::Adding,
};

const LABEL: f32 = 160.;
const NOT_CONNECTED: &str = "(Not connected)";
const VLAN_LIST: &str = "e.g. 10,20,30 or 1-50";
const VLAN_MODES: [&str; 4] = ["Untagged", "Access", "Trunk", "Private"];
const PRIVATE_ROLES: [&str; 3] = ["Isolated", "Community", "Promiscuous"];
const MIRRORING: [&str; 3] = ["None", "Destination", "Source"];
const BPS_PER_MBPS: u64 = 1_000_000;
/// 0 means no limit.
const MBPS: Number = Number::new(0, 1_000_000).optional();
const VLAN: Number = Number::new(0, 4094);

type Flag = fn(&mut NetworkAdapter) -> &mut bool;
const FLAGS: [(&str, Flag); 7] = [
    ("MAC spoofing", |n| &mut n.advanced.mac_spoofing),
    ("DHCP guard", |n| &mut n.advanced.dhcp_guard),
    ("Router guard", |n| &mut n.advanced.router_guard),
    ("NIC teaming", |n| &mut n.advanced.nic_teaming),
    ("Protected network", |n| &mut n.cluster_monitored),
    (DEVICE_NAMING, |n| &mut n.device_naming),
    ("IEEE priority tag", |n| &mut n.advanced.ieee_priority_tag),
];
const DEVICE_NAMING: &str = "Device naming";

fn to_mbps(bps: u64) -> u64 {
    (bps + BPS_PER_MBPS / 2) / BPS_PER_MBPS
}

/// Typing the shown value again keeps the exact one.
fn from_mbps(mbps: u64, original: u64) -> u64 {
    if mbps == to_mbps(original) {
        original
    } else {
        mbps * BPS_PER_MBPS
    }
}

/// What isn't at its default, for a closed card.
fn summary(nic: &NetworkAdapter) -> String {
    let vlan = match nic.vlan.mode {
        1 => Some(format!("VLAN {}", nic.vlan.access_vlan_id.max(1))),
        2 => Some("Trunk".into()),
        3 => Some("Private".into()),
        _ => None,
    };
    let mac = (!nic.dynamic_mac).then(|| "Static MAC".to_owned());
    let parts: Vec<_> = vlan.into_iter().chain(mac).collect();
    parts.join(" \u{b7} ")
}

impl VmSettings {
    pub(super) fn network(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let mut content = v_flex().gap_1p5();
        for at in 0..self.edited.nics.len() {
            content = content.child(self.nic(at, window, cx));
        }
        let queued = self.edited.new_nics.iter().enumerate().map(|(at, switch)| {
            let about = if switch.is_empty() {
                "Not connected".to_owned()
            } else {
                format!("Connect to {switch}")
            };
            self.queued_card(
                format!("unqueue-nic-{at}"),
                "New Network Adapter".into(),
                about,
                move |s| {
                    s.edited.new_nics.remove(at);
                },
                cx,
            )
        });
        let queued: Vec<_> = queued.collect();
        content
            .when(self.edited.nics.is_empty(), |d| {
                d.child(hint("This VM has no network adapters.", cx))
            })
            .children(queued)
            .child(h_flex().child(self.adder(
                Adding::Nic,
                "Add adapter...",
                self.gates.hotplug_nics,
                cx,
            )))
    }

    fn switch_names(&self) -> Vec<SharedString> {
        std::iter::once(NOT_CONNECTED.into())
            .chain(self.facts.switches.iter().map(SharedString::from))
            .collect()
    }

    pub(super) fn new_nic_form(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let switch = self.choice(
            "new-nic-switch",
            "Connect to",
            self.switch_names(),
            Some(self.placement.switch),
            |s, index| s.placement.switch = index,
            window,
            cx,
        );
        v_flex()
            .gap_1p5()
            .w(px(320.))
            .child(heading("New network adapter").pt_0())
            .child(line("Connect to", 90., switch))
            .child(h_flex().justify_end().child(button(
                "new-nic-add",
                "Add",
                true,
                |s, _, _| {
                    let switch = s.placement.switch.checked_sub(1);
                    let name = switch.and_then(|at| s.facts.switches.get(at)).cloned();
                    s.edited.new_nics.push(name.unwrap_or_default());
                    s.placement.open = None;
                },
                cx,
            )))
    }

    fn nic(&mut self, at: usize, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let edit = self.edited.nics[at].clone();
        let nic = edit.adapter;
        let guid = nic.nic_guid.clone();
        let name = if nic.name.is_empty() {
            "Network Adapter".to_owned()
        } else {
            nic.name.clone()
        };
        let selected = match nic.switch_name.as_str() {
            "" => Some(0),
            // A switch that is gone fits nothing, and stays until another is picked.
            connected => {
                let mut switches = self.facts.switches.iter();
                switches.position(|s| s == connected).map(|index| index + 1)
            }
        };
        let switch = self.choice(
            format!("switch-{guid}"),
            format!("Virtual switch of {name}"),
            self.switch_names(),
            selected,
            move |s, index| {
                let name = index.checked_sub(1).and_then(|i| s.facts.switches.get(i));
                s.edited.nics[at].adapter.switch_name = name.cloned().unwrap_or_default();
            },
            window,
            cx,
        );
        let id = format!("nic-{guid}");
        let open = self.is_expanded(&id);
        card(cx)
            .child(
                h_flex()
                    .gap_3()
                    .child(div().flex_none().child(name))
                    .child(div().flex_1().min_w_0().child(switch.disabled(edit.remove))),
            )
            .child(self.expander(id, summary(&nic), cx))
            .when(open, |card| {
                card.child(self.nic_details(at, &nic, !edit.remove, window, cx))
            })
            .child(checkbox(
                format!("remove-{guid}"),
                "Remove this adapter",
                edit.remove,
                self.gates.hotplug_nics,
                move |s, on| s.edited.nics[at].remove = on,
                cx,
            ))
    }

    fn nic_details(
        &mut self,
        at: usize,
        nic: &NetworkAdapter,
        enabled: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let gates = self.gates;
        let guid = &nic.nic_guid;
        let mac = self.text(
            format!("mac-{guid}"),
            "MAC address",
            "00:15:5D:...",
            move |s| format_mac(&s.edited.nics[at].adapter.mac_address),
            move |s, text| s.edited.nics[at].adapter.mac_address = parse_mac(&text),
            window,
            cx,
        );
        let mirroring = self.choice(
            format!("mirroring-{guid}"),
            "Port mirroring",
            MIRRORING.map(SharedString::from).into(),
            Some(usize::from(nic.advanced.port_mirroring).min(2)),
            move |s, index| {
                let NicAdvancedFeatures { port_mirroring, .. } =
                    &mut s.edited.nics[at].adapter.advanced;
                *port_mirroring = index as u8;
            },
            window,
            cx,
        );
        let min = self.number(
            format!("bandwidth-min-{guid}"),
            "Minimum bandwidth (Mbps)",
            MBPS,
            move |s| to_mbps(s.edited.nics[at].adapter.bandwidth_min_bps),
            move |s, v| {
                let original = s.original.nics[at].adapter.bandwidth_min_bps;
                s.edited.nics[at].adapter.bandwidth_min_bps = from_mbps(v, original);
            },
            window,
            cx,
        );
        let max = self.number(
            format!("bandwidth-max-{guid}"),
            "Maximum bandwidth (Mbps)",
            MBPS,
            move |s| to_mbps(s.edited.nics[at].adapter.bandwidth_max_bps),
            move |s, v| {
                let original = s.original.nics[at].adapter.bandwidth_max_bps;
                s.edited.nics[at].adapter.bandwidth_max_bps = from_mbps(v, original);
            },
            window,
            cx,
        );
        let associations = self.number(
            format!("ipsec-{guid}"),
            "Maximum security associations",
            Number::new(1, 4096),
            move |s| {
                s.edited.nics[at]
                    .adapter
                    .offload
                    .ipsec_offload_max_sa
                    .into()
            },
            move |s, v| s.edited.nics[at].adapter.offload.ipsec_offload_max_sa = v as u32,
            window,
            cx,
        );
        let flag = |label: &'static str, enabled: bool, flag: Flag| {
            checkbox(
                format!("{label}-{guid}"),
                label,
                *flag(&mut nic.clone()),
                enabled,
                move |s, on| *flag(&mut s.edited.nics[at].adapter) = on,
                cx,
            )
        };
        let flags = FLAGS.map(|(label, field)| {
            // Hyper-V names devices only for generation 2 guests.
            let supported = label != DEVICE_NAMING || gates.generation_2;
            div()
                .w(px(150.))
                .child(flag(label, enabled && supported, field))
        });
        let vmq = flag("Virtual machine queue (VMQ)", enabled, |n| {
            &mut n.offload.vmq
        });
        let sriov = flag("SR-IOV", enabled, |n| &mut n.offload.sriov);
        let ipsec = flag("IPsec task offloading", enabled, |n| {
            &mut n.offload.ipsec_offload
        });
        let dynamic_mac = flag("Dynamic", enabled && gates.off, |n| &mut n.dynamic_mac);
        let vlan = self.vlan(at, &nic.vlan, enabled, window, cx);

        v_flex()
            .pl_4()
            .gap_1()
            .child(line(
                "MAC address",
                LABEL,
                h_flex().gap_3().child(dynamic_mac).child(
                    div()
                        .w(px(160.))
                        .child(mac.disabled(!enabled || !gates.off || nic.dynamic_mac)),
                ),
            ))
            .child(vlan)
            .child(line(
                "Port mirroring",
                LABEL,
                div().w(px(180.)).child(mirroring.disabled(!enabled)),
            ))
            .child(line(
                "Bandwidth (Mbps)",
                LABEL,
                h_flex()
                    .gap_2()
                    .child("Min")
                    .child(min.disabled(!enabled))
                    .child("Max")
                    .child(max.disabled(!enabled)),
            ))
            .child(
                line(
                    "Hardware acceleration",
                    LABEL,
                    v_flex()
                        .gap_1()
                        .child(h_flex().gap_3().child(vmq).child(sriov))
                        .child(
                            h_flex().gap_2().child(ipsec).child("Max SA").child(
                                associations.disabled(!enabled || !nic.offload.ipsec_offload),
                            ),
                        ),
                )
                .items_start(),
            )
            .child(
                line(
                    "Advanced",
                    LABEL,
                    h_flex().flex_1().flex_wrap().gap_1().children(flags),
                )
                .items_start(),
            )
    }

    fn vlan(
        &mut self,
        at: usize,
        vlan: &VlanConfig,
        enabled: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let guid = self.edited.nics[at].adapter.nic_guid.clone();
        let mode = self.choice(
            format!("vlan-mode-{guid}"),
            "VLAN",
            VLAN_MODES.map(SharedString::from).into(),
            Some(usize::from(vlan.mode)),
            move |s, index| s.edited.nics[at].adapter.vlan.mode = index as u16,
            window,
            cx,
        );
        let content = v_flex().gap_1().child(line(
            "VLAN",
            LABEL,
            div().w(px(150.)).child(mode.disabled(!enabled)),
        ));
        let mut id = |name: &'static str,
                      range: Number,
                      field: fn(&mut VlanConfig) -> &mut u16,
                      this: &mut Self| {
            this.number(
                format!("{name}-{guid}"),
                name,
                range,
                move |s| {
                    let shown = *field(&mut s.edited.nics[at].adapter.vlan.clone());
                    u64::from(shown).max(range.min)
                },
                move |s, v| *field(&mut s.edited.nics[at].adapter.vlan) = v as u16,
                window,
                cx,
            )
            .disabled(!enabled)
        };
        let fields = h_flex().gap_2();
        let fields = match vlan.mode {
            1 => {
                let access = Number::new(1, 4094);
                fields.child("VLAN ID").child(id(
                    "VLAN ID",
                    access,
                    |v| &mut v.access_vlan_id,
                    self,
                ))
            }
            2 => {
                let native = id("Native VLAN", VLAN, |v| &mut v.native_vlan_id, self);
                fields
                    .child("Native")
                    .child(native)
                    .child("Allowed")
                    .child(self.vlan_list(
                        at,
                        "Allowed VLANs",
                        |v| &mut v.trunk_vlan_list,
                        enabled,
                        window,
                        cx,
                    ))
            }
            3 => {
                let role = usize::from(vlan.pvlan_mode.clamp(1, 3)) - 1;
                let primary = id("Primary VLAN", VLAN, |v| &mut v.primary_vlan_id, self);
                // Only this role reaches several secondary VLANs.
                let secondary = if PRIVATE_ROLES[role] == "Promiscuous" {
                    self.vlan_list(
                        at,
                        "Secondary VLANs",
                        |v| &mut v.secondary_vlan_list,
                        enabled,
                        window,
                        cx,
                    )
                    .into_any_element()
                } else {
                    id("Secondary VLAN", VLAN, |v| &mut v.secondary_vlan_id, self)
                        .into_any_element()
                };
                let roles = self.choice(
                    format!("vlan-role-{guid}"),
                    "Private VLAN role",
                    PRIVATE_ROLES.map(SharedString::from).into(),
                    Some(role),
                    move |s, index| s.edited.nics[at].adapter.vlan.pvlan_mode = index as u8 + 1,
                    window,
                    cx,
                );
                fields
                    .child("Primary")
                    .child(primary)
                    .child("Secondary")
                    .child(secondary)
                    .child(div().w(px(130.)).child(roles.disabled(!enabled)))
            }
            _ => return content,
        };
        content.child(line("", LABEL, fields))
    }

    fn vlan_list(
        &mut self,
        at: usize,
        label: &'static str,
        field: fn(&mut VlanConfig) -> &mut Vec<u16>,
        enabled: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let guid = &self.edited.nics[at].adapter.nic_guid;
        let list = self.text(
            format!("{label}-{guid}"),
            label,
            VLAN_LIST,
            move |s| format_vlans(field(&mut s.edited.nics[at].adapter.vlan.clone())),
            move |s, text| *field(&mut s.edited.nics[at].adapter.vlan) = parse_vlans(&text),
            window,
            cx,
        );
        div().w(px(180.)).child(list.disabled(!enabled))
    }
}

#[cfg(test)]
mod tests {
    use super::from_mbps;

    #[test]
    fn retyping_the_shown_bandwidth_keeps_the_exact_value() {
        assert_eq!(from_mbps(1, 1_234_567), 1_234_567);
        assert_eq!(from_mbps(2, 1_234_567), 2_000_000);
        assert_eq!(from_mbps(0, 1_234_567), 0);
    }
}
