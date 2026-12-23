//! Memory and processor.

use gpui_kit::{component::Disableable as _, component::h_flex, component::v_flex, prelude::*, *};
use hyprv_core::vm::MemoryConfig;
use windows::Win32::System::{
    SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX},
    Threading::{ALL_PROCESSOR_GROUPS, GetActiveProcessorCount},
};

use super::{
    VmSettings,
    controls::{Number, button, checkbox, fine_print, heading, hint, line, switch},
};

const LABEL: f32 = 180.;
const NUMA_LABEL: f32 = 220.;
const MEMORY: Number = Number::new(32, 262_144).step(64);
const WEIGHT_STEP: u32 = 100;

fn host_processors() -> u32 {
    unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) }.max(1)
}

/// Hyper-V takes memory in steps of 2 MB.
fn host_memory_mb() -> Option<u64> {
    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    unsafe { GlobalMemoryStatusEx(&mut status) }.ok()?;
    Some(status.ullTotalPhys >> 21 << 1)
}

fn snap(weight: u32) -> u32 {
    (weight.min(10_000) + WEIGHT_STEP / 2) / WEIGHT_STEP * WEIGHT_STEP
}

impl VmSettings {
    pub(super) fn memory(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let MemoryConfig {
            dynamic_enabled: dynamic,
            priority,
            ..
        } = self.edited.memory;
        let gates = self.gates;
        let startup = self.number(
            "memory-startup",
            "Startup memory (MB)",
            MEMORY,
            |s| s.edited.memory.startup_mb,
            |s, v| s.edited.memory.startup_mb = v,
            window,
            cx,
        );
        let minimum = self.number(
            "memory-min",
            "Minimum (MB)",
            MEMORY,
            |s| s.edited.memory.min_mb,
            |s, v| s.edited.memory.min_mb = v,
            window,
            cx,
        );
        let maximum = self.number(
            "memory-max",
            "Maximum (MB)",
            Number::new(32, 1_048_576).step(64),
            |s| s.edited.memory.max_mb,
            |s, v| s.edited.memory.max_mb = v,
            window,
            cx,
        );
        let buffer = self.number(
            "memory-buffer",
            "Memory buffer (%)",
            Number::new(5, 2000).step(1),
            |s| s.edited.memory.target_buffer_pct.into(),
            |s, v| s.edited.memory.target_buffer_pct = v as u32,
            window,
            cx,
        );
        let weight = self.slider(
            "memory-weight",
            "Memory weight",
            (10_000., WEIGHT_STEP as f32),
            priority as f32,
            |s, v| {
                let picked = v.round() as u32;
                let original = s.original.memory.priority;
                // A weight between two steps is still there after moving away and back.
                s.edited.memory.priority = if picked == snap(original) {
                    original
                } else {
                    picked
                };
            },
            window,
            cx,
        );
        v_flex()
            .gap_1()
            .child(line(
                "Startup memory (MB)",
                LABEL,
                startup.disabled(!gates.off),
            ))
            .child(line(
                "Dynamic memory",
                LABEL,
                switch(
                    "memory-dynamic",
                    "Dynamic memory",
                    dynamic,
                    gates.off,
                    |s, on| s.edited.memory.dynamic_enabled = on,
                    cx,
                ),
            ))
            .child(line(
                "Minimum (MB)",
                LABEL,
                minimum.disabled(!gates.off || !dynamic),
            ))
            .child(line(
                "Maximum (MB)",
                LABEL,
                maximum.disabled(!gates.off || !dynamic),
            ))
            .child(line(
                "Memory buffer (%)",
                LABEL,
                buffer.disabled(!gates.live || !dynamic),
            ))
            .child(line(
                "Memory weight",
                LABEL,
                h_flex()
                    .w(px(420.))
                    .gap_2()
                    .child(hint("Low", cx))
                    .child(
                        div()
                            .flex_1()
                            .when(!gates.live, |d| d.opacity(0.5))
                            .child(weight.disabled(!gates.live)),
                    )
                    .child(hint("High", cx))
                    .child(hint(priority.to_string(), cx).w(px(42.)).text_right()),
            ))
    }

    pub(super) fn processor(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let percent = Number::new(0, 100).step(1).thousandths();
        let gates = self.gates;
        let processor = self.edited.processor.clone();
        let of_total = |per_processor: u64| {
            let total = per_processor as f64 / 1000. * f64::from(processor.count)
                / f64::from(host_processors());
            format!("{:.0}% of total", total.min(100.))
        };
        let count = self.number(
            "cpu-count",
            "Virtual processors",
            Number::new(1, 240).step(1),
            |s| s.edited.processor.count.into(),
            |s, v| s.edited.processor.count = v as u16,
            window,
            cx,
        );
        let reserve = self.number(
            "cpu-reserve",
            "Reserve (%)",
            percent,
            |s| s.edited.processor.reservation_pct,
            |s, v| s.edited.processor.reservation_pct = v,
            window,
            cx,
        );
        let limit = self.number(
            "cpu-limit",
            "Limit (%)",
            percent,
            |s| s.edited.processor.limit_pct,
            |s, v| s.edited.processor.limit_pct = v,
            window,
            cx,
        );
        let weight = self.number(
            "cpu-weight",
            "Relative weight (0-10000)",
            Number::new(0, 10_000).step(10),
            |s| s.edited.processor.weight.into(),
            |s, v| s.edited.processor.weight = v as u32,
            window,
            cx,
        );
        let node_processors = self.number(
            "numa-processors",
            "Max processors per node",
            Number::new(1, 256).step(1),
            |s| s.edited.processor.max_processors_per_numa_node,
            |s, v| s.edited.processor.max_processors_per_numa_node = v,
            window,
            cx,
        );
        let node_memory = self.number(
            "numa-memory",
            "Max memory per node (MB)",
            Number::new(8, 4_194_304).step(256),
            |s| s.edited.memory.max_memory_per_numa_node_mb,
            |s, v| s.edited.memory.max_memory_per_numa_node_mb = v,
            window,
            cx,
        );
        let nodes = self.number(
            "numa-nodes",
            "Max NUMA nodes per socket",
            Number::new(1, 64).step(1),
            |s| s.edited.processor.max_numa_nodes_per_socket,
            |s, v| s.edited.processor.max_numa_nodes_per_socket = v,
            window,
            cx,
        );
        let threads = self.number(
            "numa-threads",
            "Hardware threads per core",
            Number::new(0, 2).step(1),
            |s| s.edited.processor.hw_threads_per_core,
            |s, v| s.edited.processor.hw_threads_per_core = v,
            window,
            cx,
        );
        v_flex()
            .gap_1()
            .child(line(
                "Virtual processors",
                LABEL,
                count.disabled(!gates.off),
            ))
            .child(line(
                "Reserve (%)",
                LABEL,
                h_flex()
                    .gap_2()
                    .child(reserve.disabled(!gates.live))
                    .child(hint(of_total(processor.reservation_pct), cx)),
            ))
            .child(line(
                "Limit (%)",
                LABEL,
                h_flex()
                    .gap_2()
                    .child(limit.disabled(!gates.live))
                    .child(hint(of_total(processor.limit_pct), cx)),
            ))
            .child(line(
                "Relative weight (0-10000)",
                LABEL,
                weight.disabled(!gates.live),
            ))
            .child(heading("Compatibility"))
            .child(checkbox(
                "cpu-compatibility",
                "Migrate to a physical computer with a different processor version",
                processor.limit_processor_features,
                gates.off,
                |s, on| s.edited.processor.limit_processor_features = on,
                cx,
            ))
            .child(fine_print(
                "Limit the processor features this virtual machine can use, to improve \
                 compatibility with different processor versions.",
                cx,
            ))
            .child(heading("NUMA topology"))
            .child(line(
                "Max processors per node",
                NUMA_LABEL,
                node_processors.disabled(!gates.off),
            ))
            .child(line(
                "Max memory per node (MB)",
                NUMA_LABEL,
                node_memory.disabled(!gates.off),
            ))
            .child(line(
                "Max NUMA nodes per socket",
                NUMA_LABEL,
                nodes.disabled(!gates.off),
            ))
            .child(line(
                "Hardware threads per core",
                NUMA_LABEL,
                threads.disabled(!gates.off),
            ))
            .child(fine_print(
                "Specify 0 for hardware threads per core to inherit the host setting.",
                cx,
            ))
            .child(h_flex().child(button(
                "numa-hardware",
                "Use hardware topology",
                gates.off,
                |s, _, _| {
                    // One node with every processor and all memory of this host.
                    let processor = &mut s.edited.processor;
                    processor.max_processors_per_numa_node = host_processors().into();
                    processor.max_numa_nodes_per_socket = 1;
                    processor.hw_threads_per_core = 0;
                    if let Some(memory) = host_memory_mb() {
                        s.edited.memory.max_memory_per_numa_node_mb = memory;
                    }
                },
                cx,
            )))
            .child(fine_print(
                "Resets the virtual NUMA topology to match this host's processors and memory.",
                cx,
            ))
    }
}
