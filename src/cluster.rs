//! `scontrol show partitions --json` + `scontrol show nodes --json`: per-partition
//! usage and the nodes behind each partition.

use std::collections::BTreeSet;

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::{
    slurm::{Message, Meta, SlurmNum, check_errors, fmt_minutes, gb},
    table::{Column, Key, View},
};

/// The partitions table. Counts and usage are over the partition's nodes.
pub static PARTITION_COLUMNS: &[Column<PartitionSummary, Cluster>] = &[
    Column {
        name: "Partition",
        shown: true,
        cell: |p, _| p.name.clone(),
        key: |p, _| Key::text(&p.name),
    },
    Column {
        name: "State",
        shown: true,
        cell: |p, _| p.state.clone(),
        key: |p, _| Key::text(&p.state),
    },
    Column {
        name: "Nodes",
        shown: true,
        cell: |p, _| p.nodes.len().to_string(),
        key: |p, _| Key::Num(p.nodes.len() as i64),
    },
    Column {
        name: "Idle",
        shown: true,
        cell: |p, c| c.count(p, NodeClass::Idle).to_string(),
        key: |p, c| Key::Num(c.count(p, NodeClass::Idle) as i64),
    },
    Column {
        name: "Mix",
        shown: true,
        cell: |p, c| c.count(p, NodeClass::Mixed).to_string(),
        key: |p, c| Key::Num(c.count(p, NodeClass::Mixed) as i64),
    },
    Column {
        name: "Alloc",
        shown: true,
        cell: |p, c| c.count(p, NodeClass::Allocated).to_string(),
        key: |p, c| Key::Num(c.count(p, NodeClass::Allocated) as i64),
    },
    Column {
        name: "Unavail",
        shown: true,
        cell: |p, c| c.count(p, NodeClass::Unavailable).to_string(),
        key: |p, c| Key::Num(c.count(p, NodeClass::Unavailable) as i64),
    },
    Column {
        name: "CPUs",
        shown: true,
        cell: |p, c| fraction(c.usage(p).cpus),
        key: |p, c| Key::ratio(c.usage(p).cpus),
    },
    Column {
        name: "GPUs",
        shown: true,
        cell: |p, c| fraction(c.usage(p).gpus),
        key: |p, c| Key::ratio(c.usage(p).gpus),
    },
    Column {
        name: "GPU types",
        shown: true,
        cell: |p, c| join(&c.usage(p).gpu_types),
        key: |p, c| Key::text(&join(&c.usage(p).gpu_types)),
    },
    Column {
        name: "MaxTime",
        shown: true,
        cell: |p, _| fmt_minutes(p.max_time),
        key: |p, _| Key::limit(p.max_time),
    },
];

/// The nodes table. Partitions only appears for the all row; see `node_view`.
pub static NODE_COLUMNS: &[Column<Node, ()>] = &[
    Column {
        name: "Node",
        shown: true,
        cell: |n, _| n.name.clone(),
        key: |n, _| Key::text(&n.name),
    },
    Column {
        name: "State",
        shown: true,
        cell: |n, _| n.state.join("+"),
        key: |n, _| Key::Num(n.class() as i64),
    },
    Column {
        name: "CPUs",
        shown: true,
        cell: |n, _| fraction((n.alloc_cpus, n.cpus)),
        key: |n, _| Key::ratio((n.alloc_cpus, n.cpus)),
    },
    Column {
        name: "Load",
        shown: true,
        cell: |n, _| format!("{:.1}", n.cpu_load as f64 / 100.0),
        key: |n, _| Key::Num(n.cpu_load as i64),
    },
    Column {
        name: "Mem(G)",
        shown: true,
        cell: |n, _| format!("{}/{}", gb(n.alloc_memory), gb(n.real_memory)),
        key: |n, _| Key::ratio((n.alloc_memory, n.real_memory)),
    },
    Column {
        name: "GPUs",
        shown: true,
        cell: |n, _| {
            let (used, total, _) = n.gpus();
            fraction((used, total))
        },
        key: |n, _| {
            let (used, total, _) = n.gpus();
            Key::ratio((used, total))
        },
    },
    Column {
        name: "GPU type",
        shown: true,
        cell: |n, _| join(&n.gpus().2),
        key: |n, _| Key::text(&join(&n.gpus().2)),
    },
    Column {
        name: "Partitions",
        shown: true,
        cell: |n, _| n.partitions.join(","),
        key: |n, _| Key::text(&n.partitions.join(",")),
    },
    // Mostly empty, so it sits last and is the column that gives up width.
    Column {
        name: "Reason",
        shown: true,
        cell: |n, _| n.reason.clone(),
        key: |n, _| Key::text(&n.reason),
    },
    Column {
        name: "Features",
        shown: false,
        cell: |n, _| n.features.join(","),
        key: |n, _| Key::text(&n.features.join(",")),
    },
];

/// `used/total`, blank when there is nothing to use.
fn fraction((used, total): (u64, u64)) -> String {
    if total == 0 {
        String::new()
    } else {
        format!("{used}/{total}")
    }
}

fn join(set: &BTreeSet<String>) -> String {
    set.iter().cloned().collect::<Vec<_>>().join(",")
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct NodesPayload {
    pub nodes: Vec<Node>,
    pub meta: Meta,
    pub errors: Vec<Message>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct PartitionsPayload {
    pub partitions: Vec<PartitionInfo>,
    pub errors: Vec<Message>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct PartitionInfo {
    pub name: String,
    pub partition: PartitionFlags,
    pub maximums: Maximums,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct PartitionFlags {
    pub state: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Maximums {
    /// Minutes.
    pub time: SlurmNum,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Node {
    pub name: String,
    pub state: Vec<String>,
    pub partitions: Vec<String>,
    pub cpus: u64,
    pub alloc_cpus: u64,
    /// Load average × 100.
    pub cpu_load: u64,
    /// Megabytes.
    pub real_memory: u64,
    pub alloc_memory: u64,
    /// e.g. `gpu:h100:8(S:0,2)`.
    pub gres: String,
    /// e.g. `gpu:h100:3(IDX:0-2)`.
    pub gres_used: String,
    pub reason: String,
    pub features: Vec<String>,
}

/// Which bucket a node counts toward in the partition summary, from free to unusable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeClass {
    Idle,
    Mixed,
    Allocated,
    Unavailable,
}

const UNAVAILABLE_FLAGS: [&str; 6] = [
    "DOWN",
    "DRAIN",
    "FAIL",
    "NOT_RESPONDING",
    "INVALID_REG",
    "MAINTENANCE",
];

impl Node {
    pub fn class(&self) -> NodeClass {
        let has = |s: &str| self.state.iter().any(|f| f == s);
        if UNAVAILABLE_FLAGS.iter().any(|f| has(f)) {
            NodeClass::Unavailable
        } else if has("MIXED") {
            NodeClass::Mixed
        } else if has("ALLOCATED") {
            NodeClass::Allocated
        } else if has("IDLE") {
            NodeClass::Idle
        } else {
            NodeClass::Unavailable
        }
    }

    pub fn gpus(&self) -> (u64, u64, BTreeSet<String>) {
        let (total, types) = parse_gpu_gres(&self.gres);
        let (used, _) = parse_gpu_gres(&self.gres_used);
        (used, total, types)
    }
}

/// Sums GPU counts across entries like `gpu:a100:2(S:2,5),gpu:l40s:1`.
/// Commas inside the parenthesised socket/index lists do not separate entries.
fn parse_gpu_gres(gres: &str) -> (u64, BTreeSet<String>) {
    let mut total = 0;
    let mut types = BTreeSet::new();
    let mut depth = 0;
    let mut entries = vec![String::new()];
    for c in gres.chars() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            ',' if depth == 0 => entries.push(String::new()),
            _ if depth == 0 => entries.last_mut().unwrap().push(c),
            _ => {}
        }
    }
    for entry in &entries {
        let parts: Vec<&str> = entry.split(':').collect();
        match parts.as_slice() {
            ["gpu", kind, n] => {
                total += n.parse().unwrap_or(0);
                types.insert(kind.to_string());
            }
            ["gpu", n] => total += n.parse().unwrap_or(0),
            _ => {}
        }
    }
    (total, types)
}

/// `(used, total)` pairs for one partition.
#[derive(Default)]
pub struct Usage {
    pub cpus: (u64, u64),
    pub gpus: (u64, u64),
    pub gpu_types: BTreeSet<String>,
}

pub struct PartitionSummary {
    pub name: String,
    /// The synthetic first row covering every node once; partitions often share nodes,
    /// so summing the real rows would count them twice.
    pub all: bool,
    pub state: String,
    pub max_time: SlurmNum,
    /// Indexes into `Cluster::nodes`.
    pub nodes: Vec<usize>,
}

pub struct Cluster {
    pub user: String,
    pub cluster: String,
    pub partitions: Vec<PartitionSummary>,
    pub nodes: Vec<Node>,
}

impl Cluster {
    pub fn parse(partitions_json: &str, nodes_json: &str) -> Result<Self> {
        let parts: PartitionsPayload = serde_json::from_str(partitions_json)
            .context("parsing scontrol show partitions --json output")?;
        check_errors("scontrol show partitions", &parts.errors)?;
        let nodes: NodesPayload = serde_json::from_str(nodes_json)
            .context("parsing scontrol show nodes --json output")?;
        check_errors("scontrol show nodes", &nodes.errors)?;

        let all = PartitionSummary {
            name: "all".to_string(),
            all: true,
            state: String::new(),
            max_time: SlurmNum::default(),
            nodes: (0..nodes.nodes.len()).collect(),
        };
        let partitions = std::iter::once(all)
            .chain(parts.partitions.into_iter().map(|p| {
                PartitionSummary {
                    nodes: (0..nodes.nodes.len())
                        .filter(|&i| nodes.nodes[i].partitions.contains(&p.name))
                        .collect(),
                    all: false,
                    state: p.partition.state.join("+"),
                    max_time: p.maximums.time,
                    name: p.name,
                }
            }))
            .collect();
        Ok(Cluster {
            user: nodes.meta.client.user,
            cluster: nodes.meta.slurm.cluster,
            partitions,
            nodes: nodes.nodes,
        })
    }

    /// Allocated vs total CPUs and GPUs over a partition's nodes.
    pub fn usage(&self, p: &PartitionSummary) -> Usage {
        let mut u = Usage::default();
        for n in self.nodes_in(p) {
            u.cpus.0 += n.alloc_cpus;
            u.cpus.1 += n.cpus;
            let (used, total, types) = n.gpus();
            u.gpus.0 += used;
            u.gpus.1 += total;
            u.gpu_types.extend(types);
        }
        u
    }

    fn count(&self, p: &PartitionSummary, class: NodeClass) -> usize {
        self.nodes_in(p).filter(|n| n.class() == class).count()
    }

    fn nodes_in<'a>(&'a self, p: &'a PartitionSummary) -> impl Iterator<Item = &'a Node> {
        p.nodes.iter().map(|&i| &self.nodes[i])
    }

    /// Partitions as listed: all first whatever the filter, the rest filtered and sorted.
    pub fn sorted_partitions(&self, view: &View, filter: &str) -> Vec<&PartitionSummary> {
        let (all, mut rest): (Vec<_>, Vec<_>) = self.partitions.iter().partition(|p| p.all);
        view.filter(PARTITION_COLUMNS, &mut rest, self, filter);
        view.sort(PARTITION_COLUMNS, &mut rest, self);
        all.into_iter().chain(rest).collect()
    }

    /// Pass the `node_view` of `p`, so the filter only sees the columns on screen.
    pub fn sorted_nodes<'a>(
        &'a self,
        p: &'a PartitionSummary,
        view: &View,
        filter: &str,
    ) -> Vec<&'a Node> {
        let mut nodes: Vec<&Node> = self.nodes_in(p).collect();
        view.filter(NODE_COLUMNS, &mut nodes, &(), filter);
        view.sort(NODE_COLUMNS, &mut nodes, &());
        nodes
    }
}

/// The node view for one partition: a partition's own nodes all share it, so the
/// Partitions column only shows for the all row.
pub fn node_view(view: &View, p: &PartitionSummary) -> View {
    let mut view = view.clone();
    if !p.all && view.visible().len() > 1 {
        for (i, shown) in &mut view.order {
            if NODE_COLUMNS[*i].name == "Partitions" {
                *shown = false;
            }
        }
    }
    view
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table::Saved;

    fn fixture() -> Cluster {
        Cluster::parse(
            include_str!("../fixtures/partitions.json"),
            include_str!("../fixtures/nodes.json"),
        )
        .unwrap()
    }

    #[test]
    fn gres_parsing() {
        let (n, t) = parse_gpu_gres("gpu:a100:2(S:2,5)");
        assert_eq!(
            (n, t.into_iter().collect::<Vec<_>>()),
            (2, vec!["a100".into()])
        );
        assert_eq!(parse_gpu_gres("gpu:mi210:0(IDX:N/A)").0, 0);
        assert_eq!(parse_gpu_gres("gpu:a40:1(S:0),gpu:4").0, 5);
        assert_eq!(parse_gpu_gres("").0, 0);
    }

    #[test]
    fn node_classes() {
        let node = |s: &[&str]| Node {
            state: s.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        };
        assert_eq!(node(&["MIXED", "PLANNED"]).class(), NodeClass::Mixed);
        assert_eq!(node(&["IDLE", "DRAIN"]).class(), NodeClass::Unavailable);
        assert_eq!(node(&["ALLOCATED"]).class(), NodeClass::Allocated);
    }

    fn default_view<T, C>(columns: &[Column<T, C>]) -> View {
        View::new(columns, &Saved::default()).0
    }

    fn partition<'a>(c: &'a Cluster, name: &str) -> &'a PartitionSummary {
        c.partitions.iter().find(|p| p.name == name).unwrap()
    }

    #[test]
    fn summarises_partitions() {
        let c = fixture();
        assert_eq!(c.cluster, "demo");
        let view = default_view(PARTITION_COLUMNS);
        let gpu = view
            .rows(PARTITION_COLUMNS, &[partition(&c, "gpu")], &c)
            .remove(0);
        // Node counts by class must add up to the partition's node count.
        let sum: usize = gpu[3..7].iter().map(|s| s.parse::<usize>().unwrap()).sum();
        assert_eq!(sum.to_string(), gpu[2]);
        assert!(gpu[9].contains("h100"), "{gpu:?}");
        assert_eq!(gpu[10], "16:00:00");
    }

    #[test]
    fn all_stays_first_whatever_the_sort() {
        let c = fixture();
        let names = |sort: &str, reverse| {
            let saved = Saved {
                sort: sort.into(),
                reverse,
                ..Saved::default()
            };
            let view = View::new(PARTITION_COLUMNS, &saved).0;
            c.sorted_partitions(&view, "")
                .iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(names("", false), ["all", "cpu", "gpu", "gpu-large"]);
        assert_eq!(names("", true), ["all", "gpu-large", "gpu", "cpu"]);
        assert_eq!(names("Nodes", true)[..2], ["all", "gpu"], "12 nodes");
    }

    #[test]
    fn nodes_sort_by_name_state_and_usage() {
        let c = fixture();
        let all = partition(&c, "all");
        let nodes = |sort: &str| {
            let saved = Saved {
                sort: sort.into(),
                ..Saved::default()
            };
            c.sorted_nodes(all, &View::new(NODE_COLUMNS, &saved).0, "")
        };
        let names = nodes("");
        assert!(names.windows(2).all(|w| w[0].name <= w[1].name), "by name");
        let states = nodes("State");
        assert!(
            states
                .windows(2)
                .all(|w| w[0].class() as u8 <= w[1].class() as u8),
            "idle first, unavailable last"
        );
        assert_eq!(states[0].class(), NodeClass::Idle);
        let cpus = nodes("CPUs");
        let ratio = |n: &Node| n.alloc_cpus as f64 / n.cpus as f64;
        assert!(cpus.windows(2).all(|w| ratio(w[0]) <= ratio(w[1])));
    }

    #[test]
    fn partitions_column_only_for_all() {
        let c = fixture();
        let view = default_view(NODE_COLUMNS);
        let names = |p| node_view(&view, partition(&c, p)).names(NODE_COLUMNS);
        assert_eq!(
            names("all")[6..],
            ["GPU type", "Partitions", "Reason"],
            "before Reason, which gives up width first"
        );
        assert!(!names("gpu").contains(&"Partitions"));
        assert!(!names("all").contains(&"Features"), "off by default");
    }

    #[test]
    fn filters_keep_all_and_match_nodes() {
        let c = fixture();
        let view = default_view(PARTITION_COLUMNS);
        let names: Vec<&str> = c
            .sorted_partitions(&view, "large")
            .iter()
            .map(|p| p.name.as_str())
            .collect();
        assert_eq!(names, ["all", "gpu-large"]);
        let nodes = default_view(NODE_COLUMNS);
        let h100 = c.sorted_nodes(partition(&c, "all"), &nodes, "H100");
        assert!(!h100.is_empty() && h100.iter().all(|n| n.gres.contains("h100")));
    }
}
