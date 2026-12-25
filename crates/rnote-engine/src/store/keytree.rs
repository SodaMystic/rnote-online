// Imports
use super::StrokeKey;
use p2d::bounding_volume::Aabb;
use p2d::math::Vector2;
use rstar::primitives::GeomWithData;

/// The rtree object that holds the bounds and [StrokeKey].
type KeyTreeObject = GeomWithData<rstar::primitives::Rectangle<[f64; 2]>, StrokeKey>;

#[derive(Debug, Default)]
/// A Rtree with [StrokeKey]'s as associated data.
///
/// Used for faster spatial queries.
pub(super) struct KeyTree {
    tree: rstar::RTree<KeyTreeObject, rstar::DefaultParams>,
    bounds: slotmap::SecondaryMap<StrokeKey, Aabb>,
}

impl KeyTree {
    /// Insert a new tree object with the given [StrokeKey] and bounds.
    pub(crate) fn insert_with_key(&mut self, key: StrokeKey, bounds: Aabb) {
        self.tree.insert(new_keytree_object(key, bounds));
        self.bounds.insert(key, bounds);
    }

    /// Removes the [KeyTreeObject] for the given key.
    pub(crate) fn remove_with_key(&mut self, key: StrokeKey) -> Option<KeyTreeObject> {
        if let Some(bounds) = self.bounds.remove(key) {
            let object_to_remove = new_keytree_object(key, bounds);
            if let Some(removed) = self.tree.remove(&object_to_remove) {
                return Some(removed);
            }
        }

        let object_to_remove = self
            .tree
            .iter()
            .find(|&object| object.data == key)?
            .to_owned();

        self.tree.remove(&object_to_remove)
    }

    /// Update the Tree with new bounds for the given key.
    ///
    /// Has to be called when the geometry of the stroke has changed.
    pub(crate) fn update_with_key(&mut self, key: StrokeKey, new_bounds: Aabb) {
        self.remove_with_key(key);
        self.insert_with_key(key, new_bounds);
    }

    /// Return the keys that intersect with the given bounds.
    pub(crate) fn keys_intersecting_bounds(&self, bounds: Aabb) -> Vec<StrokeKey> {
        self.tree
            .locate_in_envelope_intersecting(rstar::AABB::from_corners(
                [bounds.mins[0], bounds.mins[1]],
                [bounds.maxs[0], bounds.maxs[1]],
            ))
            .map(|object| object.data)
            .collect()
    }

    /// Return the keys that are completely contained in the given bounds.
    pub(crate) fn keys_in_bounds(&self, bounds: Aabb) -> Vec<StrokeKey> {
        self.tree
            .locate_in_envelope(rstar::AABB::from_corners(
                [bounds.mins[0], bounds.mins[1]],
                [bounds.maxs[0], bounds.maxs[1]],
            ))
            .map(|object| object.data)
            .collect()
    }

    /// Get containing bounds for the supplied keys.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (StrokeKey, Aabb)> {
        self.tree.iter().map(|geom| {
            let bounds = geom.geom();
            let lower = bounds.lower();
            let upper = bounds.upper();
            (
                geom.data,
                Aabb::new(
                    Vector2::new(lower[0], lower[1]),
                    Vector2::new(upper[0], upper[1]),
                ),
            )
        })
    }

    /// Return the total bounding box of all elements in the tree in O(1).
    pub(crate) fn total_bounds(&self) -> Option<Aabb> {
        if self.tree.size() == 0 {
            return None;
        }
        let envelope = self.tree.root().envelope();
        let lower = envelope.lower();
        let upper = envelope.upper();
        Some(Aabb::new(
            Vector2::new(lower[0], lower[1]),
            Vector2::new(upper[0], upper[1]),
        ))
    }

    /// Rebuild the entire rtree from the given Vec of (key, bounds).
    pub(crate) fn rebuild_from_vec(&mut self, strokes: Vec<(StrokeKey, Aabb)>) {
        let mut bounds_map = slotmap::SecondaryMap::with_capacity(strokes.len());
        let objects = strokes
            .into_iter()
            .map(|(key, bounds)| {
                bounds_map.insert(key, bounds);
                new_keytree_object(key, bounds)
            })
            .collect();

        self.tree = rstar::RTree::bulk_load(objects);
        self.bounds = bounds_map;
    }

    ///  Clear the entire tree.
    pub(crate) fn clear(&mut self) {
        *self = Self::default()
    }
}

fn new_keytree_object(key: StrokeKey, bounds: Aabb) -> KeyTreeObject {
    KeyTreeObject::new(
        rstar::primitives::Rectangle::from_corners(
            [bounds.mins[0], bounds.mins[1]],
            [bounds.maxs[0], bounds.maxs[1]],
        ),
        key,
    )
}
