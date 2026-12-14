use spawn_postgres::testing::TestSchema;

pub fn schema_url(s: &TestSchema) -> String {
    let b = s.url();
    format!(
        "{b}{}options=-csearch_path%3D{}",
        if b.contains('?') { '&' } else { '?' },
        s.name()
    )
}
