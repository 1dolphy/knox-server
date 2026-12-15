//! Zero-allocation Surface-Area-Heuristic (SAH) Dynamic AABB BVH Tree (`b2DynamicTree` / Box3D).
//!
//! Pre-allocates its entire node pool at startup (`free_list` index chain) and uses fat AABBs
//! (`FAT_MARGIN = 0.12 m`) so jittering or slowly-moving bodies never trigger tree rebuilds.

use crate::math::{Aabb3, Vec3};

pub const NULL_NODE: u32 = u32::MAX;
pub const FAT_MARGIN: f32 = 0.12;

#[derive(Clone, Copy, Debug)]
struct BvhNode {
    aabb: Aabb3,
    parent_or_next: u32,
    left: u32,
    right: u32,
    user_body: u32,
    height: i32, // -1 = free node, 0 = leaf, >0 = internal
}

impl Default for BvhNode {
    fn default() -> Self {
        Self {
            aabb: Aabb3::default(),
            parent_or_next: NULL_NODE,
            left: NULL_NODE,
            right: NULL_NODE,
            user_body: NULL_NODE,
            height: -1,
        }
    }
}

#[derive(Clone, Debug)]
pub struct DynamicBvh {
    nodes: Vec<BvhNode>,
    root: u32,
    free_head: u32,
    stack: Vec<u32>,
}

impl DynamicBvh {
    pub fn with_capacity(max_proxies: usize) -> Self {
        let cap = (max_proxies.max(16) * 2) + 8;
        let mut nodes = vec![BvhNode::default(); cap];
        for (i, node) in nodes.iter_mut().enumerate().take(cap - 1) {
            node.parent_or_next = (i + 1) as u32;
            node.height = -1;
        }
        nodes[cap - 1].parent_or_next = NULL_NODE;
        nodes[cap - 1].height = -1;
        Self {
            nodes,
            root: NULL_NODE,
            free_head: 0,
            stack: Vec::with_capacity(cap),
        }
    }

    pub fn root_id(&self) -> u32 {
        self.root
    }

    fn alloc_node(&mut self) -> Option<u32> {
        if self.free_head == NULL_NODE {
            return None;
        }
        let id = self.free_head;
        self.free_head = self.nodes[id as usize].parent_or_next;
        self.nodes[id as usize] = BvhNode {
            height: 0,
            ..BvhNode::default()
        };
        Some(id)
    }

    fn free_node(&mut self, id: u32) {
        self.nodes[id as usize].parent_or_next = self.free_head;
        self.nodes[id as usize].height = -1;
        self.free_head = id;
    }

    pub fn insert_proxy(&mut self, tight_aabb: Aabb3, user_body: u32) -> Option<u32> {
        let proxy = self.alloc_node()?;
        self.nodes[proxy as usize].aabb = tight_aabb.fatten(FAT_MARGIN);
        self.nodes[proxy as usize].user_body = user_body;
        self.nodes[proxy as usize].height = 0;
        self.insert_leaf(proxy);
        Some(proxy)
    }

    pub fn remove_proxy(&mut self, proxy: u32) {
        if (proxy as usize) < self.nodes.len() && self.nodes[proxy as usize].height >= 0 {
            self.remove_leaf(proxy);
            self.free_node(proxy);
        }
    }

    /// Updates a proxy with its new tight AABB (`0` allocations!). Returns `true` if reinserted.
    pub fn move_proxy(&mut self, proxy: u32, tight_aabb: Aabb3, displacement: Vec3) -> bool {
        let fat_cur = self.nodes[proxy as usize].aabb;
        if fat_cur.contains(tight_aabb) {
            return false;
        }
        self.remove_leaf(proxy);
        let mut expanded = tight_aabb.fatten(FAT_MARGIN);
        let pred = displacement.scale(2.0);
        if pred.x < 0.0 {
            expanded.min.x += pred.x;
        } else {
            expanded.max.x += pred.x;
        }
        if pred.y < 0.0 {
            expanded.min.y += pred.y;
        } else {
            expanded.max.y += pred.y;
        }
        if pred.z < 0.0 {
            expanded.min.z += pred.z;
        } else {
            expanded.max.z += pred.z;
        }
        self.nodes[proxy as usize].aabb = expanded;
        self.insert_leaf(proxy);
        true
    }

    #[inline]
    pub fn fat_aabb(&self, proxy: u32) -> Aabb3 {
        self.nodes[proxy as usize].aabb
    }

    /// Appends all `user_body` IDs whose fat AABB overlaps `query_aabb` (no allocation).
    /// Returns `false` if `out_bodies` was too small to hold every hit (the extra hits are
    /// dropped and the caller must count that). The traversal stack holds every node, so the
    /// traversal itself never drops a subtree.
    pub fn query_aabb(&mut self, query_aabb: Aabb3, out_bodies: &mut Vec<u32>) -> bool {
        if self.root == NULL_NODE {
            return true;
        }
        let mut complete = true;
        self.stack.clear();
        self.stack.push(self.root);
        while let Some(id) = self.stack.pop() {
            let n = self.nodes[id as usize];
            if !n.aabb.overlaps(query_aabb) {
                continue;
            }
            if n.left == NULL_NODE {
                if out_bodies.len() < out_bodies.capacity() {
                    out_bodies.push(n.user_body);
                } else {
                    complete = false;
                }
            } else {
                // capacity == node count: a tree of N nodes never needs a deeper stack
                self.stack.push(n.left);
                self.stack.push(n.right);
            }
        }
        complete
    }

    /// Height of the tree (0 for a single leaf). Without rotations this can grow past log2(n).
    pub fn height(&self) -> i32 {
        if self.root == NULL_NODE { -1 } else { self.nodes[self.root as usize].height }
    }

    /// Structural check: parents/children agree, every internal box contains its children, and
    /// the leaves are exactly `expected_leaves` in number.
    pub fn validate(&self, expected_leaves: usize) -> Result<(), String> {
        if self.root == NULL_NODE {
            return if expected_leaves == 0 { Ok(()) } else { Err("empty tree".into()) };
        }
        let mut leaves = 0usize;
        let mut stack = vec![self.root];
        while let Some(id) = stack.pop() {
            let n = self.nodes[id as usize];
            if n.height < 0 {
                return Err(format!("node {id} is on the free list but reachable"));
            }
            if n.left == NULL_NODE {
                leaves += 1;
                continue;
            }
            for ch in [n.left, n.right] {
                let c = self.nodes[ch as usize];
                if c.parent_or_next != id {
                    return Err(format!("child {ch} does not point back to parent {id}"));
                }
                if !n.aabb.contains(c.aabb) {
                    return Err(format!("node {id} does not contain child {ch}"));
                }
                stack.push(ch);
            }
        }
        if leaves != expected_leaves {
            return Err(format!("{leaves} leaves, expected {expected_leaves}"));
        }
        Ok(())
    }

    fn insert_leaf(&mut self, leaf: u32) {
        if self.root == NULL_NODE {
            self.root = leaf;
            self.nodes[leaf as usize].parent_or_next = NULL_NODE;
            return;
        }

        let leaf_aabb = self.nodes[leaf as usize].aabb;
        let mut idx = self.root;
        while self.nodes[idx as usize].left != NULL_NODE {
            let n = self.nodes[idx as usize];
            let area = n.aabb.half_area();
            let combined = n.aabb.union(leaf_aabb).half_area();
            let cost = 2.0 * combined;
            let inheritance = 2.0 * (combined - area);

            let left_n = self.nodes[n.left as usize];
            let cost_left = if left_n.left == NULL_NODE {
                leaf_aabb.union(left_n.aabb).half_area() + inheritance
            } else {
                (leaf_aabb.union(left_n.aabb).half_area() - left_n.aabb.half_area()) + inheritance
            };

            let right_n = self.nodes[n.right as usize];
            let cost_right = if right_n.left == NULL_NODE {
                leaf_aabb.union(right_n.aabb).half_area() + inheritance
            } else {
                (leaf_aabb.union(right_n.aabb).half_area() - right_n.aabb.half_area()) + inheritance
            };

            if cost < cost_left && cost < cost_right {
                break;
            }
            idx = if cost_left < cost_right {
                n.left
            } else {
                n.right
            };
        }

        let sibling = idx;
        let old_parent = self.nodes[sibling as usize].parent_or_next;
        let Some(new_parent) = self.alloc_node() else {
            return;
        };
        self.nodes[new_parent as usize].parent_or_next = old_parent;
        self.nodes[new_parent as usize].aabb = leaf_aabb.union(self.nodes[sibling as usize].aabb);
        self.nodes[new_parent as usize].height = self.nodes[sibling as usize].height + 1;
        self.nodes[new_parent as usize].left = sibling;
        self.nodes[new_parent as usize].right = leaf;
        self.nodes[sibling as usize].parent_or_next = new_parent;
        self.nodes[leaf as usize].parent_or_next = new_parent;

        if old_parent != NULL_NODE {
            if self.nodes[old_parent as usize].left == sibling {
                self.nodes[old_parent as usize].left = new_parent;
            } else {
                self.nodes[old_parent as usize].right = new_parent;
            }
        } else {
            self.root = new_parent;
        }
        self.refit_upwards(new_parent);
    }

    fn remove_leaf(&mut self, leaf: u32) {
        if leaf == self.root {
            self.root = NULL_NODE;
            return;
        }
        let parent = self.nodes[leaf as usize].parent_or_next;
        let grand = self.nodes[parent as usize].parent_or_next;
        let sibling = if self.nodes[parent as usize].left == leaf {
            self.nodes[parent as usize].right
        } else {
            self.nodes[parent as usize].left
        };

        if grand != NULL_NODE {
            if self.nodes[grand as usize].left == parent {
                self.nodes[grand as usize].left = sibling;
            } else {
                self.nodes[grand as usize].right = sibling;
            }
            self.nodes[sibling as usize].parent_or_next = grand;
            self.free_node(parent);
            self.refit_upwards(grand);
        } else {
            self.root = sibling;
            self.nodes[sibling as usize].parent_or_next = NULL_NODE;
            self.free_node(parent);
        }
        self.nodes[leaf as usize].parent_or_next = NULL_NODE;
    }

    fn refit_upwards(&mut self, mut idx: u32) {
        while idx != NULL_NODE {
            let l = self.nodes[idx as usize].left;
            let r = self.nodes[idx as usize].right;
            self.nodes[idx as usize].height =
                1 + self.nodes[l as usize].height.max(self.nodes[r as usize].height);
            self.nodes[idx as usize].aabb =
                self.nodes[l as usize].aabb.union(self.nodes[r as usize].aabb);
            idx = self.nodes[idx as usize].parent_or_next;
        }
    }
}
