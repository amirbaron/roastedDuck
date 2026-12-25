//! Says for the tables of a query again in which database they are, so that it can be bound here.
use roastedduck_ast::visit::{VisitorMut, walk_query_node, walk_table_ref};
use roastedduck_ast::{QualifiedName, QueryNode, QueryNodeKind, TableRef, TableRefKind};
use roastedduck_common::ByteString;

/// Names the catalog of all tables of `node` that are not CTEs.
pub(in crate::postgres::pushdown) fn qualify_tables(node: &mut QueryNode, catalog: &str) {
    each_table(node, &mut |name, _| {
        if name.path.len() <= 2 {
            *name = name.with_catalog(catalog);
        }
    });
}

/// Gets the name and the alias of a table.
type VisitTable<'a> = dyn FnMut(&mut QualifiedName, &ByteString) + 'a;

/// Calls `visit` for the tables that a query uses, but not for its CTEs.
pub(super) fn each_table(node: &mut QueryNode, visit: &mut VisitTable<'_>) {
    Tables {
        ctes: Vec::new(),
        visit,
    }
    .visit_query_node(node);
}

struct Tables<'a> {
    /// The CTEs that can be named where the visitor is.
    ctes: Vec<Vec<u8>>,
    visit: &'a mut VisitTable<'a>,
}

impl Tables<'_> {
    fn is_cte(&self, name: &QualifiedName) -> bool {
        name.path.len() == 1 && self.ctes.iter().any(|cte| name.name().eq_ignore_ascii_case(cte))
    }
}

impl VisitorMut for Tables<'_> {
    fn visit_query_node(&mut self, node: &mut QueryNode) {
        let outer = self.ctes.len();
        // A CTE can be named by those behind it, and by itself if it is recursive.
        for (name, cte) in node.cte_map.map.iter_mut() {
            if matches!(cte.query_node.kind, QueryNodeKind::RecursiveCte(_)) {
                self.ctes.push(name.to_vec());
                self.visit_query_node(&mut cte.query_node);
            } else {
                self.visit_query_node(&mut cte.query_node);
                self.ctes.push(name.to_vec());
            }
        }
        if let QueryNodeKind::Insert(insert) = &mut node.kind {
            // The name of the catalog is only taken from one of the two names.
            if let Some(TableRefKind::BaseTable(target)) =
                insert.table_ref.as_mut().map(|target| &mut target.kind)
            {
                target.qualified_name = insert.qualified_name.clone();
            }
            (self.visit)(&mut insert.qualified_name, &ByteString::new());
        }
        let ctes = std::mem::take(&mut node.cte_map);
        walk_query_node(self, node);
        node.cte_map = ctes;
        self.ctes.truncate(outer);
    }

    fn visit_table_ref(&mut self, table: &mut TableRef) {
        if let TableRefKind::BaseTable(base) = &mut table.kind
            && !self.is_cte(&base.qualified_name)
        {
            (self.visit)(&mut base.qualified_name, &table.alias);
        }
        walk_table_ref(self, table);
    }
}
