/// Try to resolve an agent ID to a name using static fallback mappings.
/// Dynamic resolution via `get_avatar_list` / `get_index` populates `agent_cache`.
pub fn static_resolve(_id: i64) -> Option<&'static str> {
    None
}
