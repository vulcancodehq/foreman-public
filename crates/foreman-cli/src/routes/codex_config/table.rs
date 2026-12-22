use std::collections::{BTreeMap, btree_map::Entry};

#[derive(Default)]
pub(super) struct Table {
    fields: BTreeMap<String, Field>,
}

pub(super) enum Field {
    Table(TableOrigin, Table),
    ArrayOfTables(Vec<Table>),
    Inline(Table),
    Scalar(Option<bool>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TableOrigin {
    Implicit,
    Header,
    DottedKey,
}

#[derive(Clone, Copy)]
pub(super) enum HeaderKind {
    Table,
    ArrayElement,
}

impl Table {
    pub(super) fn define_header(&mut self, keys: &[String], header: HeaderKind) -> Option<()> {
        let (key, parents) = keys.split_last()?;
        let table = self.header_parents(parents)?;
        match table.fields.entry(key.clone()) {
            Entry::Vacant(entry) => {
                let field = match header {
                    HeaderKind::Table => Field::Table(TableOrigin::Header, Self::default()),
                    HeaderKind::ArrayElement => Field::ArrayOfTables(vec![Self::default()]),
                };
                entry.insert(field);
            }
            Entry::Occupied(mut entry) => match (entry.get_mut(), header) {
                (Field::Table(origin @ TableOrigin::Implicit, _), HeaderKind::Table) => {
                    *origin = TableOrigin::Header;
                }
                (Field::ArrayOfTables(items), HeaderKind::ArrayElement) => {
                    items.push(Self::default());
                }
                _ => return None,
            },
        }
        Some(())
    }

    fn header_parents(&mut self, keys: &[String]) -> Option<&mut Self> {
        let mut table = self;
        for key in keys {
            let field = table
                .fields
                .entry(key.clone())
                .or_insert_with(|| Field::Table(TableOrigin::Implicit, Self::default()));
            table = field.as_open_table()?;
        }
        Some(table)
    }

    pub(super) fn section(&mut self, keys: &[String]) -> Option<&mut Self> {
        let mut table = self;
        for key in keys {
            table = table.fields.get_mut(key)?.as_open_table()?;
        }
        Some(table)
    }

    pub(super) fn assign(&mut self, keys: &[String], value: Field) -> Option<()> {
        let (key, parents) = keys.split_last()?;
        let mut table = self;
        for parent in parents {
            let field = table
                .fields
                .entry(parent.clone())
                .or_insert_with(|| Field::Table(TableOrigin::DottedKey, Self::default()));
            match field {
                Field::Table(origin @ (TableOrigin::Implicit | TableOrigin::DottedKey), child) => {
                    *origin = TableOrigin::DottedKey;
                    table = child;
                }
                _ => return None,
            }
        }
        match table.fields.entry(key.clone()) {
            Entry::Vacant(entry) => {
                entry.insert(value);
                Some(())
            }
            Entry::Occupied(_) => None,
        }
    }

    pub(super) fn pair_enabled(&self, plugin: &str) -> Option<bool> {
        let plugins = self.fields.get("plugins")?.as_table()?;
        let pair = plugins.fields.get(plugin)?.as_table()?;
        match pair.fields.get("enabled")? {
            Field::Scalar(enabled) => *enabled,
            _ => None,
        }
    }
}

impl Field {
    fn as_open_table(&mut self) -> Option<&mut Table> {
        match self {
            Self::Table(_, table) => Some(table),
            Self::ArrayOfTables(items) => items.last_mut(),
            Self::Inline(_) | Self::Scalar(_) => None,
        }
    }

    fn as_table(&self) -> Option<&Table> {
        match self {
            Self::Table(_, table) | Self::Inline(table) => Some(table),
            Self::ArrayOfTables(_) | Self::Scalar(_) => None,
        }
    }
}
