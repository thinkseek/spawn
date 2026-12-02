//! Shared structural type table driving recursive wire validation (R4 F3/F4).
//!
//! The SQL generator emits one recursive `{proto}_dsl_chk_t<N>(jsonb, text)`
//! PL/pgSQL validator per interned [`TypeExpr`] shape; the Rust generator
//! emits matching typed `dsl_check_t<N>` checkers plus `dsl_deser_t<N>`
//! serde wrappers. Both targets validate the SAME table built from every
//! event's *effective* field shape (`Option(T)` when the field carries the
//! `optional` keyword, otherwise the declared type) and every state field
//! type. This closes the R3 gap where safe-integer checks only covered
//! shallow `List<Int>` shapes and fields on events without a fold rule:
//! nested `List<List<Int>>`, `List<Option<Int>>`, and `List<Enum>` shapes
//! are now validated recursively on every target, for every declared event.
//!
//! Ids are assigned children-first (post-order): every nested shape gets a
//! smaller id than its parent, so generated validators reference child
//! validators with lower numbers and the emitted numbering is stable and
//! readable.

use std::collections::BTreeMap;

use crate::fold::ast::{FieldDecl, ProtocolSpec, TypeExpr};
use crate::fold::codegen_sql::to_snake;

/// Distinct structural shapes of a protocol, interned with stable ids.
#[derive(Debug, Clone)]
pub struct ShapeTable {
    /// Snake-case protocol name used in generated function names.
    proto: String,
    /// Distinct shapes in post-order; the index is the shape id (`t<id>`).
    shapes: Vec<TypeExpr>,
    /// Snake-case wire labels of each declared enum (`enum raw name` → labels).
    enum_wire: BTreeMap<String, Vec<String>>,
}

impl ShapeTable {
    /// Build the table from all event effective shapes and state field types.
    #[must_use]
    pub fn from_spec(spec: &ProtocolSpec) -> Self {
        let mut table = Self {
            proto: to_snake(&spec.name),
            shapes: Vec::new(),
            enum_wire: spec
                .enums
                .iter()
                .map(|en| {
                    (
                        en.name.clone(),
                        en.variants.iter().map(|v| to_snake(v)).collect(),
                    )
                })
                .collect(),
        };
        for ev in &spec.events {
            for f in &ev.fields {
                table.intern(&effective_field_shape(f));
            }
        }
        for sf in &spec.state.fields {
            table.intern(&sf.ty);
        }
        table
    }

    /// Intern a shape and its nested children (children first), returning the
    /// stable id of the shape. Duplicate structural shapes share one id.
    pub fn intern(&mut self, ty: &TypeExpr) -> usize {
        match ty {
            TypeExpr::Option(inner) | TypeExpr::List(inner) => {
                self.intern(inner);
            }
            TypeExpr::String
            | TypeExpr::Int
            | TypeExpr::Bool
            | TypeExpr::TimestampMs
            | TypeExpr::CommitId
            | TypeExpr::Named(_) => {}
        }
        if let Some(id) = self.shapes.iter().position(|t| t == ty) {
            return id;
        }
        let id = self.shapes.len();
        self.shapes.push(ty.clone());
        id
    }

    /// Id of a shape previously interned by [`ShapeTable::from_spec`] (or
    /// [`ShapeTable::intern`]).
    #[must_use]
    pub fn id_of(&self, ty: &TypeExpr) -> usize {
        self.shapes
            .iter()
            .position(|t| t == ty)
            .unwrap_or_else(|| panic!("ShapeTable::id_of: shape {ty:?} was not interned"))
    }

    /// All distinct shapes in post-order; the vector index is the shape id.
    #[must_use]
    pub fn shapes(&self) -> &[TypeExpr] {
        &self.shapes
    }

    /// Snake-case protocol name for generated identifiers.
    #[must_use]
    pub fn proto(&self) -> &str {
        &self.proto
    }

    /// Snake-case wire variant labels for a declared enum. Returns an empty
    /// slice for an unknown enum name (the checker rejects unknown named
    /// types before codegen).
    #[must_use]
    pub fn enum_wire_variants(&self, enum_name: &str) -> &[String] {
        self.enum_wire.get(enum_name).map_or(&[], Vec::as_slice)
    }
}

/// Effective wire-validation shape of an event field.
///
/// The `optional` keyword emits `Option<T>` plus `#[serde(default)]` and
/// permits an absent key; a required explicit `Option<T>` keeps its own
/// nullable layer and the separate key-presence guard. At the value level
/// both validate the same nullable shape; presence (key existence) is
/// enforced by the SQL `payload ? key` guard and the Rust derive missing-field
/// check, not by the shape validator.
#[must_use]
pub fn effective_field_shape(f: &FieldDecl) -> TypeExpr {
    if f.optional {
        TypeExpr::Option(Box::new(f.ty.clone()))
    } else {
        f.ty.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fold::parser::parse_fold_spec;

    const NESTED_SRC: &str = r"
protocol ShapeTableProbe version 1 {
    enum WirePhase { Idle, Working, Done }
    event nestedProbe {
        grid: List<List<Int>>;
        opt_elems: List<Option<Int>>;
        phases: List<WirePhase>;
        self_kw: Int;
        gen_kw: String;
    }
    event unfoldedProbe { task_id: Int; maybe: Option<Int>; }
    state ShapeBoard {
        grid: Option<List<List<Int>>> = null;
        tags: Option<List<String>> = null;
        n: Int = 0;
    }
    fold on unfoldedProbe { set n = task_id; }
}
";

    #[test]
    fn table_interns_children_before_parents_and_dedups() {
        let spec = parse_fold_spec(NESTED_SRC).expect("probe spec parses");
        let table = ShapeTable::from_spec(&spec);

        // The scalar Int leaf is the first interned shape.
        assert_eq!(table.id_of(&TypeExpr::Int), 0);

        let list_int = TypeExpr::List(Box::new(TypeExpr::Int));
        let list_list_int = TypeExpr::List(Box::new(list_int.clone()));
        let opt_int = TypeExpr::Option(Box::new(TypeExpr::Int));
        let list_opt_int = TypeExpr::List(Box::new(opt_int.clone()));

        let id_list_int = table.id_of(&list_int);
        let id_list_list_int = table.id_of(&list_list_int);
        let id_opt_int = table.id_of(&opt_int);
        let id_list_opt_int = table.id_of(&list_opt_int);

        // Post-order: children always precede their parents.
        assert!(id_list_int < id_list_list_int);
        assert!(table.id_of(&TypeExpr::Int) < id_list_int);
        assert!(table.id_of(&TypeExpr::Int) < id_opt_int);
        assert!(id_opt_int < id_list_opt_int);

        // Every event/state effective shape is present and resolvable.
        for ev in &spec.events {
            for f in &ev.fields {
                let eff = effective_field_shape(f);
                assert!(
                    table.shapes().contains(&eff),
                    "effective shape {eff:?} of event `{}` field `{}` must be interned",
                    ev.name,
                    f.name
                );
                let _ = table.id_of(&eff);
            }
        }
        for sf in &spec.state.fields {
            assert!(table.shapes().contains(&sf.ty));
            let _ = table.id_of(&sf.ty);
        }

        // Enum wire labels are the snake_case renderings shared by SQL/TS/Rust.
        assert_eq!(
            table.enum_wire_variants("WirePhase"),
            vec![
                "idle".to_string(),
                "working".to_string(),
                "done".to_string()
            ]
        );
        assert!(table.enum_wire_variants("Missing").is_empty());
        assert_eq!(table.proto(), "shape_table_probe");
    }

    #[test]
    fn intern_is_idempotent_for_structurally_equal_shapes() {
        let mut table = ShapeTable {
            proto: "t".to_string(),
            shapes: Vec::new(),
            enum_wire: BTreeMap::new(),
        };
        let a = TypeExpr::List(Box::new(TypeExpr::Option(Box::new(TypeExpr::Bool))));
        let b = TypeExpr::List(Box::new(TypeExpr::Option(Box::new(TypeExpr::Bool))));
        // Children-first post-order: Bool=0, Option<Bool>=1, root=2. The
        // top-level call returns the ROOT id (the last assigned id).
        assert_eq!(table.intern(&a), 2);
        // Structurally equal input reuses every interned id, including root.
        assert_eq!(table.intern(&b), 2);
        assert_eq!(table.shapes().len(), 3); // Bool, Option<Bool>, List<Option<Bool>>
        assert_eq!(table.id_of(&TypeExpr::Bool), 0);
        assert_eq!(table.id_of(&TypeExpr::Option(Box::new(TypeExpr::Bool))), 1);
        assert_eq!(table.id_of(&a), 2);
    }
}
