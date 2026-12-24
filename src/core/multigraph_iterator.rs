use crate::storage::disk_storage::from_disk_bytes::FromDiskBytes;
use crate::storage::disk_storage::from_disk_bytes::AsDiskBytes;
use std::fmt::Debug;
use std::hash::Hash;

use crate::strategies::direction_strategy::DirectionStrategy;
use crate::core::edge::EdgeView;
use crate::MultiGraph;
use crate::storage::storage_backend::StorageBackend;

pub struct NodeIter<'a, K, W, S, B>
where
    K: Clone + Eq + Hash + AsDiskBytes + FromDiskBytes,
    W: Clone + PartialEq + AsDiskBytes + FromDiskBytes,
    S: DirectionStrategy<K, W>,
    B: StorageBackend<K, W>
{
    pub(crate) graph: &'a MultiGraph<K, W, S, B>,
    pub(crate) number_of_nodes: u64,
    pub(crate) index: u64,
}

impl<K, W, S, B> Iterator for NodeIter<'_, K, W, S, B>
where
    K: Clone + Eq + Hash + AsDiskBytes + FromDiskBytes,
    W: Clone + PartialEq + AsDiskBytes + FromDiskBytes,
    S: DirectionStrategy<K, W>,
    B: StorageBackend<K, W>,
    <B as StorageBackend<K, W>>::Error: Debug,
{
    type Item = (K, Vec<EdgeView<K, W>>);
    
    /// Advances the iterator and returns the next node and its outgoing edges.
    fn next(&mut self) -> Option<Self::Item> {
        if self.number_of_nodes == 0 {
            return None;
        }

        let key = loop {
            match self
                .graph
                .adjacency_list
                .reverse_hashing_get_node_data(self.index)
            {
                Ok(Some(k)) => break k,
                Ok(None) => self.index += 1,
                Err(_) => return None,
            }
        };

        let current = self.index;
        self.index += 1;
        self.number_of_nodes -= 1;

        let edges = self
            .graph
            .adjacency_list
            //#TODO
            .get_edges(&current).expect("#TODO")
            .filter_map(|e| {
                let target = self
                    .graph
                    .adjacency_list
                    .reverse_hashing_get_node_data(e.get_target())
                    .ok()??;
                Some(EdgeView::new(&target, &e.weight))
            })
            .collect();

        Some((key, edges))
    }
}
