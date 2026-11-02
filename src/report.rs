// SPDX-License-Identifier: MPL-2.0

//! Build a report as clear as possible as to why
//! dependency solving failed.

use std::fmt::{self, Debug, Display};
use std::sync::Arc;

use crate::{Map, Package, Set, Term, VersionSet};

/// Reporter trait.
pub trait Reporter<P: Package, VS: VersionSet, M: Eq + Clone + Debug + Display> {
    /// Output type of the report.
    type Output;

    /// Generate a report from the derivation tree
    /// describing the resolution failure using the default formatter.
    fn report(derivation_tree: &DerivationTree<P, VS, M>) -> Self::Output;

    /// Generate a report from the derivation tree
    /// describing the resolution failure using a custom formatter.
    fn report_with_formatter(
        derivation_tree: &DerivationTree<P, VS, M>,
        formatter: &impl ReportFormatter<P, VS, M, Output = Self::Output>,
    ) -> Self::Output;
}

/// Explanation of why the root package's dependencies cannot be resolved.
///
/// Despite its name, this is a directed acyclic graph: several incompatibilities can share a
/// cause. Nodes are stored in a flat arena, with causes represented by [`DerivationTreeId`]s.
/// This keeps debug formatting and dropping the tree from consuming stack proportional to its
/// depth. [`DefaultStringReporter`], [`Self::packages`], and [`Self::collapse_no_versions`] also
/// use iterative traversals.
///
/// To inspect a tree, match on [`Self::root`] or look up causes with [`Self::node`]. To construct
/// or transform one, start with [`Self::new`], append causes before their parents with
/// [`Self::push`], and select the conclusion with [`Self::set_root`]. [`Self::into_nodes`] yields
/// owned nodes in cause-first order for transformations that rebuild a tree.
///
/// Cloning a tree shares its arena in constant time. Appending to a shared arena or consuming
/// it clones its nodes; subsequent edits to either tree do not affect the other. Simplifying a tree
/// with [`Self::collapse_no_versions`] rebuilds the arena and invalidates its node ids.
///
/// # Inspecting causes
///
/// Start at [`Self::root_id`] and look up each node with [`Self::node`]. Keep track of visited
/// ids to avoid expanding shared causes more than once, and use a stack for deep graphs:
///
/// ```
/// use pubgrub::{DerivationTree, DerivationTreeNode, Ranges, Set};
///
/// fn print_causes(tree: &DerivationTree<&str, Ranges<u32>, String>) {
///     let mut seen = Set::default();
///     let mut pending = vec![tree.root_id()];
///     while let Some(id) = pending.pop() {
///         if !seen.insert(id) {
///             continue;
///         }
///         match tree.node(id) {
///             DerivationTreeNode::External(external) => println!("{external}"),
///             DerivationTreeNode::Derived(derived) => {
///                 pending.push(derived.cause2);
///                 pending.push(derived.cause1);
///             }
///         }
///     }
/// }
/// ```
///
/// [`Self::nodes`] instead visits every allocated node once in allocation order, including
/// nodes unreachable from the root. Causes always precede the nodes that refer to them.
#[derive(Debug, Clone)]
pub struct DerivationTree<P: Package, VS: VersionSet, M: Eq + Clone + Debug + Display> {
    arena: Arc<Vec<DerivationTreeNode<P, VS, M>>>,
    root: DerivationTreeId,
}

/// Identifier of a node in a [DerivationTree].
///
/// An id belongs to the tree that allocated it and to clones containing that node. Appending
/// nodes and selecting a new root preserve existing ids. [`DerivationTree::collapse_no_versions`]
/// invalidates ids in the modified tree, while clones retain their own ids.
///
/// Do not use an id with an unrelated tree or with a clone that does not contain that node.
/// Ids are arena indices; lookups check bounds but cannot detect ids from another arena.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DerivationTreeId(usize);

/// An external fact or a conclusion derived from two earlier nodes in a [`DerivationTree`].
#[derive(Debug, Clone)]
pub enum DerivationTreeNode<P: Package, VS: VersionSet, M: Eq + Clone + Debug + Display> {
    /// External incompatibility.
    External(External<P, VS, M>),
    /// Incompatibility derived from two others.
    Derived(Derived<P, VS>),
}

/// Incompatibility that is not derived from other incompatibilities.
#[derive(Debug, Clone)]
pub enum External<P: Package, VS: VersionSet, M: Eq + Clone + Debug + Display> {
    /// Initial incompatibility aiming at picking the root package for the first decision.
    NotRoot(P, VS::V),
    /// There are no versions in the given set for this package.
    NoVersions(P, VS),
    /// Incompatibility coming from the dependencies of a given package.
    FromDependencyOf(P, VS, P, VS),
    /// The package is unusable for reasons outside pubgrub.
    Custom(P, VS, M),
}

/// Incompatibility derived from two causes in the same [`DerivationTree`].
///
/// Both causes must already exist when this incompatibility is added with [`DerivationTree::push`].
/// Causes can be shared by several nodes; reporters can use their ids to recognize repeated
/// explanations. [`DefaultStringReporter`] detects this sharing automatically.
#[derive(Debug, Clone)]
pub struct Derived<P: Package, VS: VersionSet> {
    /// Terms of the incompatibility.
    pub terms: Map<P, Term<VS>>,
    /// First cause, looked up with [`DerivationTree::node`].
    pub cause1: DerivationTreeId,
    /// Second cause, looked up with [`DerivationTree::node`].
    pub cause2: DerivationTreeId,
}

impl<P: Package, VS: VersionSet, M: Eq + Clone + Debug + Display> DerivationTree<P, VS, M> {
    /// Start a tree with an external incompatibility as its root.
    ///
    /// ```
    /// use pubgrub::{DerivationTree, DerivationTreeNode, Derived, External, Map, Ranges};
    ///
    /// let mut tree = DerivationTree::<&str, Ranges<u32>, String>::new(
    ///     External::NoVersions("bar", Ranges::full()),
    /// );
    /// let missing = tree.root_id();
    /// let dependency = tree.push(DerivationTreeNode::External(External::FromDependencyOf(
    ///     "foo", Ranges::full(), "bar", Ranges::full(),
    /// )));
    /// let conclusion = tree.push(DerivationTreeNode::Derived(Derived {
    ///     terms: Map::from_iter([("foo", pubgrub::Term::Positive(Ranges::full()))]),
    ///     cause1: dependency,
    ///     cause2: missing,
    /// }));
    /// tree.set_root(conclusion);
    /// ```
    pub fn new(external: External<P, VS, M>) -> Self {
        Self {
            arena: Arc::new(vec![DerivationTreeNode::External(external)]),
            root: DerivationTreeId(0),
        }
    }

    /// Append a node, returning its id. The root is unchanged.
    ///
    /// Causes must already have been allocated in this tree. This keeps nodes in topological
    /// order and prevents cycles.
    ///
    /// # Panics
    ///
    /// Panics if either cause is outside this tree's arena.
    pub fn push(&mut self, node: DerivationTreeNode<P, VS, M>) -> DerivationTreeId {
        if let DerivationTreeNode::Derived(derived) = &node {
            assert!(derived.cause1.0 < self.arena.len(), "invalid first cause");
            assert!(derived.cause2.0 < self.arena.len(), "invalid second cause");
        }
        Self::alloc_node(Arc::make_mut(&mut self.arena), node)
    }

    /// Select the tree's conclusion. The id must belong to this tree.
    ///
    /// # Panics
    ///
    /// Panics if the id is outside this tree's arena.
    pub fn set_root(&mut self, root: DerivationTreeId) {
        assert!(root.0 < self.arena.len(), "invalid root");
        self.root = root;
    }

    /// Iterate over all allocated nodes and their ids, with causes before their parents.
    ///
    /// Each node is yielded once, including nodes unreachable from the root. For a traversal
    /// starting at the conclusion, follow the causes from [`Self::root_id`] instead.
    pub fn nodes(
        &self,
    ) -> impl ExactSizeIterator<Item = (DerivationTreeId, &DerivationTreeNode<P, VS, M>)> {
        self.arena
            .iter()
            .enumerate()
            .map(|(id, node)| (DerivationTreeId(id), node))
    }

    /// Consume the arena, yielding each node and its old id, with causes before their parents.
    ///
    /// This includes nodes unreachable from the root. Save [`Self::root_id`] before consuming
    /// the tree if you need to identify its conclusion. When rebuilding a tree, map each old id
    /// to the id returned by [`Self::push`] for use in subsequent causes. Nodes are moved out
    /// when this tree owns the arena exclusively, or cloned if another tree shares it.
    ///
    /// ```
    /// use pubgrub::{DerivationTree, DerivationTreeNode, Map, Ranges};
    ///
    /// fn rebuild(tree: DerivationTree<&str, Ranges<u32>, String>)
    ///     -> DerivationTree<&str, Ranges<u32>, String>
    /// {
    ///     let root = tree.root_id();
    ///     let mut nodes = tree.into_nodes();
    ///     // A cause-first arena always begins with an external incompatibility.
    ///     let (first_id, DerivationTreeNode::External(first)) = nodes.next().unwrap() else {
    ///         unreachable!();
    ///     };
    ///     let mut rebuilt = DerivationTree::new(first);
    ///     let mut ids = Map::from_iter([(first_id, rebuilt.root_id())]);
    ///     for (old_id, mut node) in nodes {
    ///         if let DerivationTreeNode::Derived(derived) = &mut node {
    ///             derived.cause1 = ids[&derived.cause1];
    ///             derived.cause2 = ids[&derived.cause2];
    ///         }
    ///         // Apply any desired changes to the node before adding it.
    ///         ids.insert(old_id, rebuilt.push(node));
    ///     }
    ///     rebuilt.set_root(ids[&root]);
    ///     rebuilt
    /// }
    /// ```
    pub fn into_nodes(
        self,
    ) -> impl ExactSizeIterator<Item = (DerivationTreeId, DerivationTreeNode<P, VS, M>)> {
        Arc::unwrap_or_clone(self.arena)
            .into_iter()
            .enumerate()
            .map(|(id, node)| (DerivationTreeId(id), node))
    }

    pub(crate) fn from_arena(
        arena: Vec<DerivationTreeNode<P, VS, M>>,
        root: DerivationTreeId,
    ) -> Self {
        debug_assert!(root.0 < arena.len());
        Self {
            arena: Arc::new(arena),
            root,
        }
    }

    pub(crate) fn alloc_node(
        arena: &mut Vec<DerivationTreeNode<P, VS, M>>,
        node: DerivationTreeNode<P, VS, M>,
    ) -> DerivationTreeId {
        let id = DerivationTreeId(arena.len());
        arena.push(node);
        id
    }

    /// Return the id of the root incompatibility.
    pub fn root_id(&self) -> DerivationTreeId {
        self.root
    }

    /// Return the root incompatibility.
    pub fn root(&self) -> &DerivationTreeNode<P, VS, M> {
        self.node(self.root)
    }

    /// Return a node from the derivation tree. The id must belong to this tree.
    ///
    /// # Panics
    ///
    /// Panics if the id is outside this tree's arena.
    pub fn node(&self, id: DerivationTreeId) -> &DerivationTreeNode<P, VS, M> {
        &self.arena[id.0]
    }

    fn derived(&self, id: DerivationTreeId) -> &Derived<P, VS> {
        match self.node(id) {
            DerivationTreeNode::Derived(derived) => derived,
            DerivationTreeNode::External(_) => panic!("expected derived incompatibility"),
        }
    }

    fn external(&self, id: DerivationTreeId) -> &External<P, VS, M> {
        match self.node(id) {
            DerivationTreeNode::External(external) => external,
            DerivationTreeNode::Derived(_) => panic!("expected external incompatibility"),
        }
    }

    /// Get all packages referred to by nodes reachable from the root.
    pub fn packages(&self) -> Set<&P> {
        let mut packages = Set::default();
        let mut seen = Set::default();
        let mut stack = vec![self.root];
        while let Some(id) = stack.pop() {
            if !seen.insert(id) {
                continue;
            }
            match self.node(id) {
                DerivationTreeNode::External(external) => match external {
                    External::FromDependencyOf(p, _, p2, _) => {
                        packages.insert(p);
                        packages.insert(p2);
                    }
                    External::NoVersions(p, _)
                    | External::NotRoot(p, _)
                    | External::Custom(p, _, _) => {
                        packages.insert(p);
                    }
                },
                DerivationTreeNode::Derived(derived) => {
                    packages.extend(derived.terms.keys());
                    stack.push(derived.cause1);
                    stack.push(derived.cause2);
                }
            }
        }
        packages
    }

    /// Simplify the explanation by merging [`External::NoVersions`] causes where possible.
    ///
    /// A missing version range is folded into the dependency cause it is paired with, or
    /// removed when the other cause is already derived. Causes that cannot be merged, such
    /// as a root requirement or custom unavailability reason, are preserved.
    ///
    /// Only use this when the [`DependencyProvider`](crate::DependencyProvider) has access
    /// to all versions. In offline mode, missing versions may be important to the explanation.
    ///
    /// Each reachable node is processed once, preserving shared causes. This rebuilds the
    /// arena and invalidates previously obtained node ids; obtain the new root with
    /// [`Self::root_id`]. Other clones of the tree are unaffected.
    pub fn collapse_no_versions(&mut self) {
        let mut reachable = vec![false; self.arena.len()];
        let mut stack = vec![self.root];
        while let Some(id) = stack.pop() {
            if std::mem::replace(&mut reachable[id.0], true) {
                continue;
            }
            if let DerivationTreeNode::Derived(derived) = self.node(id) {
                stack.push(derived.cause1);
                stack.push(derived.cause2);
            }
        }

        let mut arena = Vec::with_capacity(self.arena.len());
        let mut remapped = vec![None; self.arena.len()];
        // Allocation order puts causes before their parents, including shared causes.
        // Rebuild each reachable node once, leaving the original tree intact until done.
        for (old_id, node) in self.arena.iter().enumerate() {
            if !reachable[old_id] {
                continue;
            }
            let replacement = match node {
                DerivationTreeNode::External(_) => None,
                DerivationTreeNode::Derived(derived) => {
                    let cause1 = remapped[derived.cause1.0].expect("cause must precede its parent");
                    let cause2 = remapped[derived.cause2.0].expect("cause must precede its parent");
                    match (self.node(derived.cause1), self.node(derived.cause2)) {
                        (DerivationTreeNode::External(External::NoVersions(package, set)), _) => {
                            Self::merge_no_versions(&mut arena, cause2, package, set)
                        }
                        (_, DerivationTreeNode::External(External::NoVersions(package, set))) => {
                            Self::merge_no_versions(&mut arena, cause1, package, set)
                        }
                        _ => None,
                    }
                }
            };
            let id = replacement.unwrap_or_else(|| {
                let mut node = node.clone();
                if let DerivationTreeNode::Derived(derived) = &mut node {
                    derived.cause1 = remapped[derived.cause1.0].unwrap();
                    derived.cause2 = remapped[derived.cause2.0].unwrap();
                }
                Self::alloc_node(&mut arena, node)
            });
            remapped[old_id] = Some(id);
        }

        let root = remapped[self.root.0].expect("root must be reachable");
        *self = Self::from_arena(arena, root);
    }

    fn merge_no_versions(
        arena: &mut Vec<DerivationTreeNode<P, VS, M>>,
        id: DerivationTreeId,
        package: &P,
        set: &VS,
    ) -> Option<DerivationTreeId> {
        let external = match &arena[id.0] {
            // Preserve the existing simplification of a derived sibling without copying its graph.
            DerivationTreeNode::Derived(_) => return Some(id),
            DerivationTreeNode::External(External::FromDependencyOf(p1, r1, p2, r2)) => {
                if p1 == package {
                    External::FromDependencyOf(p1.clone(), r1.union(set), p2.clone(), r2.clone())
                } else {
                    External::FromDependencyOf(p1.clone(), r1.clone(), p2.clone(), r2.union(set))
                }
            }
            // Only dependency causes have a version range we can widen.
            DerivationTreeNode::External(
                External::NotRoot(_, _) | External::NoVersions(_, _) | External::Custom(_, _, _),
            ) => return None,
        };
        Some(Self::alloc_node(
            arena,
            DerivationTreeNode::External(external),
        ))
    }
}

impl<P: Package, VS: VersionSet, M: Eq + Clone + Debug + Display> Display for External<P, VS, M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRoot(package, version) => {
                write!(f, "we are solving dependencies of {package} {version}")
            }
            Self::NoVersions(package, set) => {
                if set == &VS::full() {
                    write!(f, "there is no available version for {package}")
                } else {
                    write!(f, "there is no version of {package} in {set}")
                }
            }
            Self::Custom(package, set, metadata) => {
                if set == &VS::full() {
                    write!(f, "dependencies of {package} are unavailable {metadata}")
                } else {
                    write!(
                        f,
                        "dependencies of {package} at version {set} are unavailable {metadata}"
                    )
                }
            }
            Self::FromDependencyOf(p, set_p, dep, set_dep) => {
                if set_p == &VS::full() && set_dep == &VS::full() {
                    write!(f, "{p} depends on {dep}")
                } else if set_p == &VS::full() {
                    write!(f, "{p} depends on {dep} {set_dep}")
                } else if set_dep == &VS::full() {
                    write!(f, "{p} {set_p} depends on {dep}")
                } else {
                    write!(f, "{p} {set_p} depends on {dep} {set_dep}")
                }
            }
        }
    }
}

/// Trait for formatting outputs in the reporter.
pub trait ReportFormatter<P: Package, VS: VersionSet, M: Eq + Clone + Debug + Display> {
    /// Output type of the report.
    type Output;

    /// Format an [External] incompatibility.
    fn format_external(&self, external: &External<P, VS, M>) -> Self::Output;

    /// Format terms of an incompatibility.
    fn format_terms(&self, terms: &Map<P, Term<VS>>) -> Self::Output;

    /// Simplest case, we just combine two external incompatibilities.
    fn explain_both_external(
        &self,
        external1: &External<P, VS, M>,
        external2: &External<P, VS, M>,
        current_terms: &Map<P, Term<VS>>,
    ) -> Self::Output;

    /// Both causes have already been explained so we use their refs.
    fn explain_both_ref(
        &self,
        ref_id1: usize,
        derived1: &Derived<P, VS>,
        ref_id2: usize,
        derived2: &Derived<P, VS>,
        current_terms: &Map<P, Term<VS>>,
    ) -> Self::Output;

    /// One cause is derived (already explained so one-line),
    /// the other is a one-line external cause,
    /// and finally we conclude with the current incompatibility.
    fn explain_ref_and_external(
        &self,
        ref_id: usize,
        derived: &Derived<P, VS>,
        external: &External<P, VS, M>,
        current_terms: &Map<P, Term<VS>>,
    ) -> Self::Output;

    /// Add an external cause to the chain of explanations.
    fn and_explain_external(
        &self,
        external: &External<P, VS, M>,
        current_terms: &Map<P, Term<VS>>,
    ) -> Self::Output;

    /// Add an already explained incompat to the chain of explanations.
    fn and_explain_ref(
        &self,
        ref_id: usize,
        derived: &Derived<P, VS>,
        current_terms: &Map<P, Term<VS>>,
    ) -> Self::Output;

    /// Add an already explained incompat to the chain of explanations.
    fn and_explain_prior_and_external(
        &self,
        prior_external: &External<P, VS, M>,
        external: &External<P, VS, M>,
        current_terms: &Map<P, Term<VS>>,
    ) -> Self::Output;
}

/// Default formatter for the default reporter.
#[derive(Default, Debug)]
pub struct DefaultStringReportFormatter;

impl<P: Package, VS: VersionSet, M: Eq + Clone + Debug + Display> ReportFormatter<P, VS, M>
    for DefaultStringReportFormatter
{
    type Output = String;

    fn format_external(&self, external: &External<P, VS, M>) -> String {
        external.to_string()
    }

    fn format_terms(&self, terms: &Map<P, Term<VS>>) -> Self::Output {
        let terms_vec: Vec<_> = terms.iter().collect();
        match terms_vec.as_slice() {
            [] => "version solving failed".into(),
            // TODO: special case when that unique package is root.
            [(package, Term::Positive(range))] => format!("{package} {range} is forbidden"),
            [(package, Term::Negative(range))] => format!("{package} {range} is mandatory"),
            [(p1, Term::Positive(r1)), (p2, Term::Negative(r2))] => self.format_external(
                &External::<_, _, M>::FromDependencyOf(p1, r1.clone(), p2, r2.clone()),
            ),
            [(p1, Term::Negative(r1)), (p2, Term::Positive(r2))] => self.format_external(
                &External::<_, _, M>::FromDependencyOf(p2, r2.clone(), p1, r1.clone()),
            ),
            slice => {
                let str_terms: Vec<_> = slice.iter().map(|(p, t)| format!("{p} {t}")).collect();
                str_terms.join(", ") + " are incompatible"
            }
        }
    }

    /// Simplest case, we just combine two external incompatibilities.
    fn explain_both_external(
        &self,
        external1: &External<P, VS, M>,
        external2: &External<P, VS, M>,
        current_terms: &Map<P, Term<VS>>,
    ) -> String {
        // TODO: order should be chosen to make it more logical.
        format!(
            "Because {} and {}, {}.",
            self.format_external(external1),
            self.format_external(external2),
            ReportFormatter::<P, VS, M>::format_terms(self, current_terms)
        )
    }

    /// Both causes have already been explained so we use their refs.
    fn explain_both_ref(
        &self,
        ref_id1: usize,
        derived1: &Derived<P, VS>,
        ref_id2: usize,
        derived2: &Derived<P, VS>,
        current_terms: &Map<P, Term<VS>>,
    ) -> String {
        // TODO: order should be chosen to make it more logical.
        format!(
            "Because {} ({}) and {} ({}), {}.",
            ReportFormatter::<P, VS, M>::format_terms(self, &derived1.terms),
            ref_id1,
            ReportFormatter::<P, VS, M>::format_terms(self, &derived2.terms),
            ref_id2,
            ReportFormatter::<P, VS, M>::format_terms(self, current_terms)
        )
    }

    /// One cause is derived (already explained so one-line),
    /// the other is a one-line external cause,
    /// and finally we conclude with the current incompatibility.
    fn explain_ref_and_external(
        &self,
        ref_id: usize,
        derived: &Derived<P, VS>,
        external: &External<P, VS, M>,
        current_terms: &Map<P, Term<VS>>,
    ) -> String {
        // TODO: order should be chosen to make it more logical.
        format!(
            "Because {} ({}) and {}, {}.",
            ReportFormatter::<P, VS, M>::format_terms(self, &derived.terms),
            ref_id,
            self.format_external(external),
            ReportFormatter::<P, VS, M>::format_terms(self, current_terms)
        )
    }

    /// Add an external cause to the chain of explanations.
    fn and_explain_external(
        &self,
        external: &External<P, VS, M>,
        current_terms: &Map<P, Term<VS>>,
    ) -> String {
        format!(
            "And because {}, {}.",
            self.format_external(external),
            ReportFormatter::<P, VS, M>::format_terms(self, current_terms)
        )
    }

    /// Add an already explained incompat to the chain of explanations.
    fn and_explain_ref(
        &self,
        ref_id: usize,
        derived: &Derived<P, VS>,
        current_terms: &Map<P, Term<VS>>,
    ) -> String {
        format!(
            "And because {} ({}), {}.",
            ReportFormatter::<P, VS, M>::format_terms(self, &derived.terms),
            ref_id,
            ReportFormatter::<P, VS, M>::format_terms(self, current_terms)
        )
    }

    /// Add an already explained incompat to the chain of explanations.
    fn and_explain_prior_and_external(
        &self,
        prior_external: &External<P, VS, M>,
        external: &External<P, VS, M>,
        current_terms: &Map<P, Term<VS>>,
    ) -> String {
        format!(
            "And because {} and {}, {}.",
            self.format_external(prior_external),
            self.format_external(external),
            ReportFormatter::<P, VS, M>::format_terms(self, current_terms)
        )
    }
}

/// Default reporter able to generate an explanation as a [`String`].
///
/// Traverses the graph iteratively and explains shared causes once, using line references
/// for subsequent occurrences. Sharing is detected from node ids in the current graph.
pub struct DefaultStringReporter {
    /// Number of explanations already with a line reference.
    ref_count: usize,
    /// Nodes that have already been explained and marked with a line reference.
    /// Node ids are the keys, and line references are the values.
    line_refs: Map<DerivationTreeId, usize>,
    /// Nodes with more than one incoming edge in the reachable graph.
    shared_nodes: Set<DerivationTreeId>,
    /// Accumulated lines of the report already generated.
    lines: Vec<String>,
}

/// Pending work for a depth-first explanation. Continuations run after their causes,
/// replacing recursive calls while preserving the report's ordering and line references.
#[derive(Clone, Copy)]
enum ReportStep {
    Build(DerivationTreeId),
    ExplainCauses(DerivationTreeId),
    RecordReference(DerivationTreeId),
    AfterFirstCause(DerivationTreeId),
    AndExplainRef {
        ref_id: usize,
        derived: DerivationTreeId,
        current: DerivationTreeId,
    },
    AndExplainExternal {
        external: DerivationTreeId,
        current: DerivationTreeId,
    },
    AndExplainPriorAndExternal {
        prior_external: DerivationTreeId,
        external: DerivationTreeId,
        current: DerivationTreeId,
    },
}

impl DefaultStringReporter {
    /// Find shared nodes in the current graph, including sharing introduced by simplification.
    fn new<P: Package, VS: VersionSet, M: Eq + Clone + Debug + Display>(
        tree: &DerivationTree<P, VS, M>,
    ) -> Self {
        let mut seen = Set::default();
        let mut shared_nodes = Set::default();
        let mut stack = vec![tree.root_id()];
        while let Some(id) = stack.pop() {
            if !seen.insert(id) {
                shared_nodes.insert(id);
                continue;
            }
            if let DerivationTreeNode::Derived(derived) = tree.node(id) {
                stack.push(derived.cause1);
                stack.push(derived.cause2);
            }
        }
        Self {
            ref_count: 0,
            line_refs: Map::default(),
            shared_nodes,
            lines: Vec::new(),
        }
    }

    fn build<
        P: Package,
        VS: VersionSet,
        M: Eq + Clone + Debug + Display,
        F: ReportFormatter<P, VS, M, Output = String>,
    >(
        &mut self,
        tree: &DerivationTree<P, VS, M>,
        root: DerivationTreeId,
        formatter: &F,
    ) {
        let mut stack = vec![ReportStep::Build(root)];
        while let Some(step) = stack.pop() {
            match step {
                ReportStep::Build(id) => {
                    stack.push(ReportStep::RecordReference(id));
                    stack.push(ReportStep::ExplainCauses(id));
                }
                ReportStep::RecordReference(id) => {
                    if self.shared_nodes.contains(&id) && self.line_ref_of(id).is_none() {
                        self.add_line_ref();
                        self.line_refs.insert(id, self.ref_count);
                    }
                }
                ReportStep::ExplainCauses(current_id) => {
                    let current = tree.derived(current_id);
                    match (tree.node(current.cause1), tree.node(current.cause2)) {
                        (
                            DerivationTreeNode::External(external1),
                            DerivationTreeNode::External(external2),
                        ) => {
                            self.lines.push(formatter.explain_both_external(
                                external1,
                                external2,
                                &current.terms,
                            ));
                        }
                        (DerivationTreeNode::Derived(_), DerivationTreeNode::External(_)) => self
                            .push_report_one_each(
                                &mut stack,
                                tree,
                                current.cause1,
                                current.cause2,
                                current_id,
                                formatter,
                            ),
                        (DerivationTreeNode::External(_), DerivationTreeNode::Derived(_)) => self
                            .push_report_one_each(
                                &mut stack,
                                tree,
                                current.cause2,
                                current.cause1,
                                current_id,
                                formatter,
                            ),
                        (
                            DerivationTreeNode::Derived(derived1),
                            DerivationTreeNode::Derived(derived2),
                        ) => {
                            match (
                                self.line_ref_of(current.cause1),
                                self.line_ref_of(current.cause2),
                            ) {
                                (Some(ref1), Some(ref2)) => {
                                    self.lines.push(formatter.explain_both_ref(
                                        ref1,
                                        derived1,
                                        ref2,
                                        derived2,
                                        &current.terms,
                                    ));
                                }
                                (Some(ref1), None) => {
                                    stack.push(ReportStep::AndExplainRef {
                                        ref_id: ref1,
                                        derived: current.cause1,
                                        current: current_id,
                                    });
                                    stack.push(ReportStep::Build(current.cause2));
                                }
                                (None, Some(ref2)) => {
                                    stack.push(ReportStep::AndExplainRef {
                                        ref_id: ref2,
                                        derived: current.cause2,
                                        current: current_id,
                                    });
                                    stack.push(ReportStep::Build(current.cause1));
                                }
                                (None, None) => {
                                    stack.push(ReportStep::AfterFirstCause(current_id));
                                    stack.push(ReportStep::Build(current.cause1));
                                }
                            }
                        }
                    }
                }
                ReportStep::AfterFirstCause(current) => {
                    let first = tree.derived(current).cause1;
                    // The first explanation needs a reference even when it is not shared.
                    if self.line_ref_of(first).is_none() {
                        self.add_line_ref();
                        self.line_refs.insert(first, self.ref_count);
                    }
                    self.lines.push(String::new());
                    // Explaining the first cause may also have explained the second one.
                    // Re-check both references before deciding which work remains.
                    stack.push(ReportStep::ExplainCauses(current));
                }
                ReportStep::AndExplainRef {
                    ref_id,
                    derived,
                    current,
                } => {
                    self.lines.push(formatter.and_explain_ref(
                        ref_id,
                        tree.derived(derived),
                        &tree.derived(current).terms,
                    ));
                }
                ReportStep::AndExplainExternal { external, current } => {
                    self.lines.push(formatter.and_explain_external(
                        tree.external(external),
                        &tree.derived(current).terms,
                    ));
                }
                ReportStep::AndExplainPriorAndExternal {
                    prior_external,
                    external,
                    current,
                } => {
                    self.lines.push(formatter.and_explain_prior_and_external(
                        tree.external(prior_external),
                        tree.external(external),
                        &tree.derived(current).terms,
                    ));
                }
            }
        }
    }

    fn push_report_one_each<
        P: Package,
        VS: VersionSet,
        M: Eq + Clone + Debug + Display,
        F: ReportFormatter<P, VS, M, Output = String>,
    >(
        &mut self,
        stack: &mut Vec<ReportStep>,
        tree: &DerivationTree<P, VS, M>,
        derived_id: DerivationTreeId,
        external_id: DerivationTreeId,
        current_id: DerivationTreeId,
        formatter: &F,
    ) {
        let derived = tree.derived(derived_id);
        match self.line_ref_of(derived_id) {
            Some(ref_id) => self.lines.push(formatter.explain_ref_and_external(
                ref_id,
                derived,
                tree.external(external_id),
                &tree.derived(current_id).terms,
            )),
            None if self.shared_nodes.contains(&derived_id) => {
                stack.push(ReportStep::AndExplainExternal {
                    external: external_id,
                    current: current_id,
                });
                stack.push(ReportStep::Build(derived_id));
            }
            // Inline a two-step chain only when neither skipped conclusion is shared.
            // Shared conclusions need their own explanation and cached reference.
            None => match (tree.node(derived.cause1), tree.node(derived.cause2)) {
                (DerivationTreeNode::Derived(_), DerivationTreeNode::External(_))
                    if !self.shared_nodes.contains(&derived.cause1) =>
                {
                    stack.push(ReportStep::AndExplainPriorAndExternal {
                        prior_external: derived.cause2,
                        external: external_id,
                        current: current_id,
                    });
                    stack.push(ReportStep::Build(derived.cause1));
                }
                (DerivationTreeNode::External(_), DerivationTreeNode::Derived(_))
                    if !self.shared_nodes.contains(&derived.cause2) =>
                {
                    stack.push(ReportStep::AndExplainPriorAndExternal {
                        prior_external: derived.cause1,
                        external: external_id,
                        current: current_id,
                    });
                    stack.push(ReportStep::Build(derived.cause2));
                }
                _ => {
                    stack.push(ReportStep::AndExplainExternal {
                        external: external_id,
                        current: current_id,
                    });
                    stack.push(ReportStep::Build(derived_id));
                }
            },
        }
    }

    // Helper functions ########################################################

    fn add_line_ref(&mut self) {
        let new_count = self.ref_count + 1;
        self.ref_count = new_count;
        if let Some(line) = self.lines.last_mut() {
            *line = format!("{line} ({new_count})");
        }
    }

    fn line_ref_of(&self, id: DerivationTreeId) -> Option<usize> {
        self.line_refs.get(&id).copied()
    }
}

impl<P: Package, VS: VersionSet, M: Eq + Clone + Debug + Display> Reporter<P, VS, M>
    for DefaultStringReporter
{
    type Output = String;

    fn report(derivation_tree: &DerivationTree<P, VS, M>) -> Self::Output {
        let formatter = DefaultStringReportFormatter;
        match derivation_tree.root() {
            DerivationTreeNode::External(external) => formatter.format_external(external),
            DerivationTreeNode::Derived(_) => {
                let mut reporter = Self::new(derivation_tree);
                reporter.build(derivation_tree, derivation_tree.root_id(), &formatter);
                reporter.lines.join("\n")
            }
        }
    }

    fn report_with_formatter(
        derivation_tree: &DerivationTree<P, VS, M>,
        formatter: &impl ReportFormatter<P, VS, M, Output = Self::Output>,
    ) -> Self::Output {
        match derivation_tree.root() {
            DerivationTreeNode::External(external) => formatter.format_external(external),
            DerivationTreeNode::Derived(_) => {
                let mut reporter = Self::new(derivation_tree);
                reporter.build(derivation_tree, derivation_tree.root_id(), formatter);
                reporter.lines.join("\n")
            }
        }
    }
}
