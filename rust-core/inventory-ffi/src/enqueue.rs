//! Pure, scalar and provider-free ordinary enqueue admission.

use super::{INVALID, hold_graph};

#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub extern "C" fn memory_inventory_enqueue_v1(
    output: u64,
    nodes: u64,
    content: u64,
    active: u64,
    changed: u64,
    missing: u64,
    private: u64,
    wanted: u64,
    cold_parents: u64,
    cold_children: u64,
    roots: u64,
    edges: u64,
    w0: u64,
    w1: u64,
    w2: u64,
    w3: u64,
    w4: u64,
    w5: u64,
    w6: u64,
    w7: u64,
    w8: u64,
    w9: u64,
) -> u64 {
    if !(1..=50).contains(&nodes)
        || (content | active | changed | missing | private | wanted | cold_parents | cold_children)
            >> nodes
            != 0
    {
        return INVALID;
    }
    let Some(base_held) = hold_graph(
        nodes,
        roots,
        edges,
        [w0, w1, w2, w3, w4, w5, w6, w7, w8, w9],
    ) else {
        return INVALID;
    };
    // Cold children are attached only once and don't seed a second
    // recursive closure, exactly like the existing cold-plan decision.
    let held = base_held
        | if base_held & cold_parents != 0 {
            cold_children
        } else {
            0
        };
    match output {
        0 => content & active & changed & wanted & !(missing | private | cold_parents | held),
        1 => base_held,
        _ => INVALID,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enqueue_projects_source_and_lineage_gates() {
        let graph = (1 << 6) | (1 << 12) | (2 << 18) | (3 << 24) | (4 << 30);
        // root 0→1→2; reached parent 2 excludes cold child 3. The edge
        // from cold child 3 to 4 is not part of the original closure.
        let flags = (1 << 8) - 1;
        let run = |kind, active, graph| {
            memory_inventory_enqueue_v1(
                kind,
                8,
                flags,
                active,
                flags,
                1 << 5,
                1 << 6,
                flags,
                1 << 2,
                1 << 3,
                1,
                3,
                graph,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
            )
        };
        assert_eq!(run(0, flags & !(1 << 7), graph), 1 << 4);
        assert_eq!(run(1, flags, graph), 0b0111);
        assert_eq!(run(0, 1 << 8, graph), INVALID);
        assert_eq!(run(0, flags, graph | 1 << 63), INVALID);
    }
}
