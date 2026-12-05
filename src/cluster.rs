//! `scontrol show partitions --json` + `scontrol show nodes --json`: per-partition
//! usage and the nodes behind each partition.

use std::collections::BTreeSet;

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::slurm::{Message, Meta, Rows, SlurmNum, check_errors, fmt_minutes, gb};

pub const PARTITION_COLUMNS: [&str; 11] = [
    "Partition",
    "State",
    "Nodes",
    "Idle",
    "Mix",
    "Alloc",
    "Unavail",
    "CPUs",
    "GPUs",
    "GPU types",
    "MaxTime",
];

pub const NODE_COLUMNS: [&str; 8] = [
    "Node", "State", "CPUs", "Load", "Mem(G)", "GPUs", "GPU type", "Reason",
];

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
}

/// Which bucket a node counts toward in the partition summary.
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

    fn row(&self) -> Vec<String> {
        let (used, total, types) = self.gpus();
        vec![
            self.name.clone(),
            self.state.join("+"),
            format!("{}/{}", self.alloc_cpus, self.cpus),
            format!("{:.1}", self.cpu_load as f64 / 100.0),
            format!("{}/{}", gb(self.alloc_memory), gb(self.real_memory)),
            if total == 0 {
                String::new()
            } else {
                format!("{used}/{total}")
            },
            types.into_iter().collect::<Vec<_>>().join(","),
            self.reason.clone(),
        ]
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
    pub fn usage(&self, partition: usize) -> Usage {
        let mut u = Usage::default();
        for n in self.nodes_of(partition) {
            u.cpus.0 += n.alloc_cpus;
            u.cpus.1 += n.cpus;
            let (used, total, types) = n.gpus();
            u.gpus.0 += used;
            u.gpus.1 += total;
            u.gpu_types.extend(types);
        }
        u
    }

    pub fn partition_rows(&self) -> Rows {
        self.partitions
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let nodes = self.nodes_of(i);
                let count = |c| nodes.iter().filter(|n| n.class() == c).count().to_string();
                let Usage {
                    cpus: (cpu_used, cpu_total),
                    gpus: (gpu_used, gpu_total),
                    gpu_types,
                } = self.usage(i);
                vec![
                    p.name.clone(),
                    p.state.clone(),
                    nodes.len().to_string(),
                    count(NodeClass::Idle),
                    count(NodeClass::Mixed),
                    count(NodeClass::Allocated),
                    count(NodeClass::Unavailable),
                    format!("{cpu_used}/{cpu_total}"),
                    if gpu_total == 0 {
                        String::new()
                    } else {
                        format!("{gpu_used}/{gpu_total}")
                    },
                    gpu_types.into_iter().collect::<Vec<_>>().join(","),
                    fmt_minutes(p.max_time),
                ]
            })
            .collect()
    }

    /// Nodes of one partition, by name.
    pub fn nodes_of(&self, partition: usize) -> Vec<&Node> {
        let mut nodes: Vec<&Node> = self
            .partitions
            .get(partition)
            .map(|p| p.nodes.iter().map(|&i| &self.nodes[i]).collect())
            .unwrap_or_default();
        nodes.sort_by(|a, b| a.name.cmp(&b.name));
        nodes
    }

    fn is_all(&self, partition: usize) -> bool {
        self.partitions.get(partition).is_some_and(|p| p.all)
    }

    /// The node table's header: the all row adds which partitions each node is in, before
    /// Reason, which is mostly empty and so the right column to give up width.
    pub fn node_columns(&self, partition: usize) -> Vec<&'static str> {
        let mut columns = NODE_COLUMNS.to_vec();
        if self.is_all(partition) {
            columns.insert(columns.len() - 1, "Partitions");
        }
        columns
    }

    pub fn node_rows(&self, partition: usize) -> Rows {
        let all = self.is_all(partition);
        self.nodes_of(partition)
            .iter()
            .map(|n| {
                let mut row = n.row();
                if all {
                    row.insert(row.len() - 1, n.partitions.join(","));
                }
                row
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn summarises_partitions() {
        let c = fixture();
        assert_eq!(c.cluster, "demo");
        let rows = c.partition_rows();
        let gpu = rows.iter().find(|r| r[0] == "gpu").unwrap();
        // Node counts by class must add up to the partition's node count.
        let sum: usize = gpu[3..7].iter().map(|s| s.parse::<usize>().unwrap()).sum();
        assert_eq!(sum.to_string(), gpu[2]);
        assert!(gpu[9].contains("h100"), "{gpu:?}");
        assert_eq!(gpu[10], "16:00:00");
    }

    #[test]
    fn lists_nodes_of_partition() {
        let c = fixture();
        let idx = c
            .partitions
            .iter()
            .position(|p| p.name == "gpu-large")
            .unwrap();
        let rows = c.node_rows(idx);
        assert!(!rows.is_empty());
        assert!(
            rows.windows(2).all(|w| w[0][0] <= w[1][0]),
            "sorted by name"
        );
        assert!(
            rows.iter().all(|r| r[5].contains('/')),
            "every gpu-large node has GPUs"
        );
    }
}
