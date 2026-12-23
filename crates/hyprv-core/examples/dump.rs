//! Prints this host's VMs as JSON on stdout and poll timings on stderr.

use std::time::{Duration, Instant, SystemTime};

use hyprv_core::model::{
    DiskKind, NetworkAdapter, NicAdvancedFeatures, NicOffloadFeatures, Snapshot, VirtualDisk,
    VirtualMachine, VlanConfig,
};
use hyprv_core::vm::{ConnectStatus, VmManager};
use serde_json::{Value, json};

fn main() -> anyhow::Result<()> {
    hyprv_core::wmi::init()?;
    let started = Instant::now();
    let manager = VmManager::start();
    let connected = || {
        let status = manager.connect_status();
        anyhow::ensure!(status == ConnectStatus::Ok, status.message());
        Ok(())
    };
    connected()?;
    eprintln!("connected after {:?}", started.elapsed());

    let events = manager.events();
    while !manager.has_polled() {
        events.recv_blocking()?;
    }
    connected()?;
    eprintln!("first snapshot after {:?}", started.elapsed());
    // Guests answer later than the host; a heartbeat of 2 means one will.
    while started.elapsed() < Duration::from_secs(60)
        && manager
            .all()
            .iter()
            .any(|vm| vm.heartbeat_state == 2 && vm.kvp_os_name.is_empty())
    {
        events.recv_blocking()?;
    }
    eprintln!("guests reported after {:?}", started.elapsed());
    let vms: Vec<Value> = manager.all().iter().map(vm).collect();
    println!("{}", serde_json::to_string_pretty(&vms)?);

    for _ in 0..10 {
        let started = Instant::now();
        let finished = manager.kick_poll_and_wait(Duration::from_secs(15));
        eprintln!("kicked poll: {:?}, finished: {finished}", started.elapsed());
    }
    Ok(())
}

/// Seconds since the Unix epoch.
fn time(at: &Option<SystemTime>) -> Value {
    at.and_then(|at| at.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(Value::Null, |since| json!(since.as_secs_f64()))
}

// The patterns below name every field, so a new one fails to compile here.

fn vm(vm: &VirtualMachine) -> Value {
    let VirtualMachine {
        guid,
        element_name,
        state,
        pending_state_change,
        pending_job_label,
        status_text,
        enhanced_session_available,
        num_processors,
        memory_assigned_mb,
        memory_demand_mb,
        memory_pressure_pct,
        processor_load_pct,
        uptime_ms,
        creation_time,
        guest_os,
        config_version,
        generation,
        notes,
        heartbeat_state,
        shutdown_service_available,
        cpu_history_pct,
        memory_history_mb,
        snapshots,
        secure_boot_enabled,
        secure_boot_template_id,
        auto_start_action,
        auto_stop_action,
        auto_start_delay_seconds,
        tpm_enabled,
        encrypt_state_enabled,
        config_data_root,
        snapshot_data_root,
        swap_file_data_root,
        user_snapshot_type,
        automatic_checkpoints_enabled,
        bios_guid,
        mem_startup_mb,
        dynamic_memory_enabled,
        mem_min_mb,
        mem_max_mb,
        guest_ipv4,
        guest_ipv6,
        network_adapters,
        disks,
        kvp_os_name,
        kvp_os_version,
        kvp_os_build_number,
        kvp_fqdn,
        kvp_integration_services_version,
    } = vm;
    let mut out = json!({
        "guid": guid,
        "element_name": element_name,
        "state": format!("{state:?}"),
        "pending_state_change": pending_state_change,
        "pending_job_label": pending_job_label,
        "status_text": status_text,
        "enhanced_session_available": enhanced_session_available,
        "num_processors": num_processors,
        "memory_assigned_mb": memory_assigned_mb,
        "memory_demand_mb": memory_demand_mb,
        "memory_pressure_pct": memory_pressure_pct,
        "processor_load_pct": processor_load_pct,
        "uptime_ms": uptime_ms,
        "creation_time": time(creation_time),
        "guest_os": guest_os,
        "config_version": config_version,
        "generation": generation,
        "notes": notes,
        "heartbeat_state": heartbeat_state,
        "shutdown_service_available": shutdown_service_available,
        "cpu_history_pct": cpu_history_pct,
        "memory_history_mb": memory_history_mb,
        "snapshots": snapshots.iter().map(snapshot).collect::<Vec<_>>(),
        "secure_boot_enabled": secure_boot_enabled,
        "secure_boot_template_id": secure_boot_template_id,
    });
    let rest = json!({
        "auto_start_action": auto_start_action,
        "auto_stop_action": auto_stop_action,
        "auto_start_delay_seconds": auto_start_delay_seconds,
        "tpm_enabled": tpm_enabled,
        "encrypt_state_enabled": encrypt_state_enabled,
        "config_data_root": config_data_root,
        "snapshot_data_root": snapshot_data_root,
        "swap_file_data_root": swap_file_data_root,
        "user_snapshot_type": user_snapshot_type,
        "automatic_checkpoints_enabled": automatic_checkpoints_enabled,
        "bios_guid": bios_guid,
        "mem_startup_mb": mem_startup_mb,
        "dynamic_memory_enabled": dynamic_memory_enabled,
        "mem_min_mb": mem_min_mb,
        "mem_max_mb": mem_max_mb,
        "guest_ipv4": guest_ipv4,
        "guest_ipv6": guest_ipv6,
        "network_adapters": network_adapters.iter().map(adapter).collect::<Vec<_>>(),
        "disks": disks.iter().map(disk).collect::<Vec<_>>(),
        "kvp_os_name": kvp_os_name,
        "kvp_os_version": kvp_os_version,
        "kvp_os_build_number": kvp_os_build_number,
        "kvp_fqdn": kvp_fqdn,
        "kvp_integration_services_version": kvp_integration_services_version,
    });
    if let (Value::Object(out), Value::Object(rest)) = (&mut out, rest) {
        out.extend(rest);
    }
    out
}

fn snapshot(snapshot: &Snapshot) -> Value {
    let Snapshot {
        path,
        instance_id,
        parent_instance_id,
        element_name,
        depth,
        creation_time,
        is_current,
    } = snapshot;
    json!({
        "path": path,
        "instance_id": instance_id,
        "parent_instance_id": parent_instance_id,
        "element_name": element_name,
        "depth": depth,
        "creation_time": time(creation_time),
        "is_current": is_current,
    })
}

fn disk(disk: &VirtualDisk) -> Value {
    let VirtualDisk {
        kind,
        path,
        file_size_bytes,
    } = disk;
    let kind = match kind {
        DiskKind::Hdd => "hdd",
        DiskKind::Dvd => "dvd",
        DiskKind::Other => "other",
    };
    json!({ "kind": kind, "path": path, "file_size_bytes": file_size_bytes })
}

fn adapter(adapter: &NetworkAdapter) -> Value {
    let NetworkAdapter {
        nic_guid,
        name,
        mac_address,
        dynamic_mac,
        switch_name,
        vlan,
        advanced,
        offload,
        cluster_monitored,
        bandwidth_max_bps,
        bandwidth_min_bps,
        device_naming,
        ipv4,
        ipv6,
        connected,
    } = adapter;
    let VlanConfig {
        mode,
        access_vlan_id,
        native_vlan_id,
        trunk_vlan_list,
        primary_vlan_id,
        secondary_vlan_id,
        pvlan_mode,
        secondary_vlan_list,
    } = vlan;
    let NicAdvancedFeatures {
        mac_spoofing,
        dhcp_guard,
        router_guard,
        nic_teaming,
        port_mirroring,
        ieee_priority_tag,
    } = advanced;
    let NicOffloadFeatures {
        vmq,
        sriov,
        ipsec_offload,
        ipsec_offload_max_sa,
    } = offload;
    json!({
        "nic_guid": nic_guid,
        "name": name,
        "mac_address": mac_address,
        "dynamic_mac": dynamic_mac,
        "switch_name": switch_name,
        "vlan": {
            "mode": mode,
            "access_vlan_id": access_vlan_id,
            "native_vlan_id": native_vlan_id,
            "trunk_vlan_list": trunk_vlan_list,
            "primary_vlan_id": primary_vlan_id,
            "secondary_vlan_id": secondary_vlan_id,
            "pvlan_mode": pvlan_mode,
            "secondary_vlan_list": secondary_vlan_list,
        },
        "advanced": {
            "mac_spoofing": mac_spoofing,
            "dhcp_guard": dhcp_guard,
            "router_guard": router_guard,
            "nic_teaming": nic_teaming,
            "port_mirroring": port_mirroring,
            "ieee_priority_tag": ieee_priority_tag,
        },
        "offload": {
            "vmq": vmq,
            "sriov": sriov,
            "ipsec_offload": ipsec_offload,
            "ipsec_offload_max_sa": ipsec_offload_max_sa,
        },
        "cluster_monitored": cluster_monitored,
        "bandwidth_max_bps": bandwidth_max_bps,
        "bandwidth_min_bps": bandwidth_min_bps,
        "device_naming": device_naming,
        "ipv4": ipv4,
        "ipv6": ipv6,
        "connected": connected,
    })
}
