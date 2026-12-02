//! A tree-sitter node together with the file it belongs to, shared by the
//! language analyses (tree-sitter nodes do not know their file).

use std::collections::VecDeque;

use tree_sitter::Node;

/// A node and the file it is in (tree-sitter nodes do not know their file).
#[derive(Clone, Copy)]
pub(super) struct N<'t> {
    pub(super) f: usize,
    pub(super) n: Node<'t>,
}

impl PartialEq for N<'_> {
    fn eq(&self, o: &Self) -> bool {
        self.f == o.f && self.n.id() == o.n.id()
    }
}
impl Eq for N<'_> {}
impl std::hash::Hash for N<'_> {
    fn hash<H: std::hash::Hasher>(&self, h: &mut H) {
        self.f.hash(h);
        self.n.id().hash(h);
    }
}

impl<'t> N<'t> {
    pub(super) fn kind(&self) -> &'static str {
        self.n.kind()
    }
    pub(super) fn is(&self, k: &str) -> bool {
        self.n.kind() == k
    }
    pub(super) fn line(&self) -> usize {
        self.n.start_position().row + 1
    }
    pub(super) fn wrap(&self, n: Node<'t>) -> N<'t> {
        N { f: self.f, n }
    }
    /// A field child, with parentheses removed (Python's AST has none).
    pub(super) fn field(&self, name: &str) -> Option<N<'t>> {
        self.n.child_by_field_name(name).map(|c| unparen(self.wrap(c)))
    }
    /// Named children, without comments, parentheses removed.
    pub(super) fn kids(&self) -> Vec<N<'t>> {
        (0..self.n.named_child_count())
            .filter_map(|i| self.n.named_child(i))
            .filter(|c| !matches!(c.kind(), "comment" | "line_comment" | "block_comment"))
            .map(|c| unparen(self.wrap(c)))
            .collect()
    }
    /// The parent, skipping parentheses.
    pub(super) fn parent(&self) -> Option<N<'t>> {
        let mut p = self.n.parent()?;
        while p.kind() == "parenthesized_expression" {
            p = p.parent()?;
        }
        Some(self.wrap(p))
    }
    /// Breadth-first walk of the subtree (the order Python's `ast.walk` uses).
    pub(super) fn walk(&self) -> Vec<N<'t>> {
        let mut out = Vec::new();
        let mut q = VecDeque::from([self.n]);
        while let Some(n) = q.pop_front() {
            out.push(self.wrap(n));
            for i in 0..n.child_count() {
                if let Some(c) = n.child(i) {
                    q.push_back(c);
                }
            }
        }
        out
    }
}

pub(super) fn unparen(mut n: N<'_>) -> N<'_> {
    while n.is("parenthesized_expression") {
        let inner = (0..n.n.named_child_count())
            .filter_map(|i| n.n.named_child(i))
            .find(|c| !matches!(c.kind(), "comment" | "line_comment" | "block_comment"));
        match inner {
            Some(c) => n = n.wrap(c),
            None => break,
        }
    }
    n
}

impl<'t> N<'t> {
    /// Pre-order (source order) walk of the subtree.
    pub(super) fn preorder(&self) -> Vec<N<'t>> {
        let mut out = Vec::new();
        let mut stack = vec![self.n];
        while let Some(n) = stack.pop() {
            out.push(self.wrap(n));
            for i in (0..n.child_count()).rev() {
                if let Some(c) = n.child(i) {
                    stack.push(c);
                }
            }
        }
        out
    }
}

