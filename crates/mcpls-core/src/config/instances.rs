//! Which workspace roots each server instance of a `per_root` entry serves.
//!
//! One assignment drives routing, `workspaceFolders`, file watching and
//! publish ownership, so they cannot disagree.

use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Most servers one `per_root` entry starts.
pub const MAX_INSTANCES_PER_ENTRY: usize = 8;

/// The position of a workspace root in the configured list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct RootIndex(pub usize);

/// The position of an instance among those of one `per_root` entry, the first
/// being the one for paths outside every root.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct InstanceIndex(usize);

/// The key of the innermost of `roots` containing `path`.
pub fn innermost_root<K, P: AsRef<Path>>(
    roots: impl IntoIterator<Item = (K, P)>,
    path: &Path,
) -> Option<K> {
    roots
        .into_iter()
        .filter(|(_, root)| path.starts_with(root))
        .max_by_key(|(_, root)| root.as_ref().components().count())
        .map(|(key, _)| key)
}

/// Every workspace root assigned to exactly one instance of a `per_root` entry.
#[derive(Debug)]
pub struct RootAssignment {
    /// Each workspace root, in configured order, with the instance serving it.
    roots: Vec<(PathBuf, InstanceIndex)>,
    /// The root of each instance, in instance order.
    instance_roots: Vec<RootIndex>,
}

impl RootAssignment {
    /// Assigns the canonical `roots` to one instance per root in `matched`, up
    /// to [`MAX_INSTANCES_PER_ENTRY`]; `None` without any.
    ///
    /// A root goes to the innermost instance root containing it, else to the
    /// first instance.
    pub fn new(roots: &[PathBuf], matched: &[RootIndex]) -> Option<Self> {
        let (instance_roots, instance_paths): (Vec<RootIndex>, Vec<&PathBuf>) = matched
            .iter()
            .filter_map(|&index| Some((index, roots.get(index.0)?)))
            .take(MAX_INSTANCES_PER_ENTRY)
            .unzip();
        if instance_roots.is_empty() {
            return None;
        }
        let roots = roots
            .iter()
            .map(|root| {
                let instances = instance_paths
                    .iter()
                    .enumerate()
                    .map(|(position, path)| (InstanceIndex(position), path));
                let owner = innermost_root(instances, root).unwrap_or_default();
                (root.clone(), owner)
            })
            .collect();
        Some(Self {
            roots,
            instance_roots,
        })
    }

    /// The number of instances.
    const fn instance_count(&self) -> usize {
        self.instance_roots.len()
    }

    /// The instance serving `path`: that of the innermost workspace root
    /// containing it, else the first.
    fn owner_of(&self, path: &Path) -> InstanceIndex {
        let owners = self.roots.iter().map(|(root, owner)| (*owner, root));
        innermost_root(owners, path).unwrap_or_default()
    }
}

/// One instance of a `per_root` entry and the roots assigned to it.
#[derive(Debug, Clone)]
pub struct InstanceScope {
    assignment: Arc<RootAssignment>,
    instance: InstanceIndex,
}

impl InstanceScope {
    /// The scope of every instance of `assignment`, in instance order.
    pub fn all(assignment: RootAssignment) -> impl Iterator<Item = Self> {
        let count = assignment.instance_count();
        let assignment = Arc::new(assignment);
        (0..count).map(move |position| Self {
            assignment: Arc::clone(&assignment),
            instance: InstanceIndex(position),
        })
    }

    /// Whether this instance serves files at `path`.
    pub fn owns(&self, path: &Path) -> bool {
        self.assignment.owner_of(path) == self.instance
    }

    /// Whether the entry runs more than one server.
    pub fn is_split(&self) -> bool {
        self.assignment.instance_count() > 1
    }

    /// The instance's own root first, then every other root assigned to it.
    pub fn folders(&self) -> Vec<PathBuf> {
        let assignment = &self.assignment;
        let own = assignment.instance_roots.get(self.instance.0).copied();
        let others = assignment
            .roots
            .iter()
            .enumerate()
            .filter(|&(position, &(_, owner))| {
                owner == self.instance && own != Some(RootIndex(position))
            })
            .map(|(_, (root, _))| root);
        own.and_then(|index| assignment.roots.get(index.0))
            .map(|(root, _)| root)
            .into_iter()
            .chain(others)
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(names: &[&str]) -> Vec<PathBuf> {
        names.iter().map(PathBuf::from).collect()
    }

    fn scopes(roots: &[&str], matched: &[usize]) -> Vec<InstanceScope> {
        let matched: Vec<RootIndex> = matched.iter().copied().map(RootIndex).collect();
        InstanceScope::all(RootAssignment::new(&paths(roots), &matched).unwrap()).collect()
    }

    #[test]
    fn every_root_belongs_to_exactly_one_instance() {
        let roots = ["/a", "/a/inner", "/a/inner/deeper", "/plain", "/b"];
        let scopes = scopes(&roots, &[0, 1, 4]);

        assert_eq!(scopes.len(), 3);
        assert_eq!(scopes[0].folders(), paths(&["/a", "/plain"]));
        assert_eq!(scopes[1].folders(), paths(&["/a/inner", "/a/inner/deeper"]));
        assert_eq!(scopes[2].folders(), paths(&["/b"]));
        for root in roots {
            let owners = scopes
                .iter()
                .filter(|scope| scope.owns(Path::new(root)))
                .count();
            assert_eq!(owners, 1, "{root}");
        }
    }

    #[test]
    fn nested_roots_do_not_depend_on_their_order() {
        for (roots, inner) in [(["/a", "/a/inner"], 1), (["/a/inner", "/a"], 0)] {
            let scopes = scopes(&roots, &[0, 1]);

            assert!(
                scopes[inner].owns(Path::new("/a/inner/main.php")),
                "{roots:?}"
            );
            assert!(
                scopes[1 - inner].owns(Path::new("/a/main.php")),
                "{roots:?}"
            );
        }
    }

    #[test]
    fn roots_past_the_cap_and_outside_paths_go_to_the_first_instance() {
        let names: Vec<String> = (0..10).map(|i| format!("/r{i}")).collect();
        let roots: Vec<&str> = names.iter().map(String::as_str).collect();
        let matched: Vec<usize> = (0..10).collect();

        let scopes = scopes(&roots, &matched);

        assert_eq!(scopes.len(), MAX_INSTANCES_PER_ENTRY);
        assert_eq!(scopes[0].folders(), paths(&["/r0", "/r8", "/r9"]));
        assert!(scopes[0].owns(Path::new("/elsewhere/file")));
    }

    #[test]
    fn an_entry_without_a_matching_root_has_no_assignment() {
        assert!(RootAssignment::new(&paths(&["/a"]), &[]).is_none());
    }
}
