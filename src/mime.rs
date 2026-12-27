// SPDX-License-Identifier: GPL-2.0-or-later

//! 过滤链定义与最低成本解析（M2）。

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};

#[derive(Debug, Clone)]
pub struct Conv {
    pub src: String,
    pub dst: String,
    pub cost: i32,
    pub program: String,
}

/// 找一条从 `src` 到 `dst` 的**最低累计 cost** 过滤链，返回程序路径。
///
/// 用 Dijkstra 而不是 BFS：BFS 按跳数选链，会选中「1 跳 cost=100」
/// 而忽略「2 跳 cost=2」的更便宜路径。
pub fn resolve(convs: &[Conv], src: &str, dst: &str) -> Option<Vec<String>> {
    let src = src.to_ascii_lowercase();
    let dst = dst.to_ascii_lowercase();
    if src == dst {
        return Some(Vec::new());
    }
    let mut adj: HashMap<String, Vec<(String, String, i32)>> = HashMap::new();
    for c in convs {
        adj.entry(c.src.clone())
            .or_default()
            .push((c.dst.clone(), c.program.clone(), c.cost));
    }

    let mut heap: BinaryHeap<Reverse<(i32, String, Vec<String>)>> = BinaryHeap::new();
    heap.push(Reverse((0, src.clone(), Vec::new())));
    let mut best: HashMap<String, i32> = HashMap::new();
    best.insert(src.clone(), 0);

    while let Some(Reverse((cost, node, path))) = heap.pop() {
        if node == dst {
            return Some(path);
        }
        if cost > *best.get(&node).unwrap_or(&i32::MAX) {
            continue;
        }
        let mut edges = adj.get(&node).cloned().unwrap_or_default();
        edges.sort_by_key(|e| e.2);
        for (next, program, edge_cost) in edges {
            let next_cost = cost + edge_cost;
            if next_cost < *best.get(&next).unwrap_or(&i32::MAX) {
                best.insert(next.clone(), next_cost);
                let mut np = path.clone();
                np.push(program);
                heap.push(Reverse((next_cost, next, np)));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_same_type_is_empty_chain() {
        assert_eq!(resolve(&[], "a/b", "a/b"), Some(Vec::new()));
    }

    fn conv(src: &str, dst: &str, cost: i32, program: &str) -> Conv {
        Conv {
            src: src.into(),
            dst: dst.into(),
            cost,
            program: program.into(),
        }
    }

    #[test]
    fn resolve_single_hop() {
        let c = vec![conv(
            "application/pdf",
            "application/vnd.cups-raster",
            100,
            "pdftoraster",
        )];
        assert_eq!(
            resolve(&c, "application/pdf", "application/vnd.cups-raster"),
            Some(vec!["pdftoraster".to_string()])
        );
    }

    #[test]
    fn resolve_multi_hop() {
        let c = vec![
            conv(
                "application/pdf",
                "application/vnd.cups-raster",
                100,
                "pdftoraster",
            ),
            conv("text/plain", "application/pdf", 100, "texttopdf"),
        ];
        assert_eq!(
            resolve(&c, "text/plain", "application/vnd.cups-raster"),
            Some(vec!["texttopdf".to_string(), "pdftoraster".to_string()])
        );
    }

    #[test]
    fn resolve_prefers_lower_cost_over_fewer_hops() {
        // 直达 1 跳 cost=100；两跳各 cost=1。BFS 会错误地选直达。
        let c = vec![
            conv("a/b", "c/d", 100, "direct"),
            conv("a/b", "e/f", 1, "hop1"),
            conv("e/f", "c/d", 1, "hop2"),
        ];
        assert_eq!(
            resolve(&c, "a/b", "c/d"),
            Some(vec!["hop1".to_string(), "hop2".to_string()])
        );
    }

    #[test]
    fn resolve_impossible_is_none() {
        let c = vec![conv(
            "application/pdf",
            "application/vnd.cups-raster",
            100,
            "pdftoraster",
        )];
        assert_eq!(
            resolve(&c, "image/jpeg", "application/vnd.cups-raster"),
            None
        );
    }
}
