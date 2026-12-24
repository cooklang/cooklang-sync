// @generated automatically by Diesel CLI.

diesel::table! {
    file_records (id) {
        id -> Integer,
        user_id -> Integer,
        path -> Text,
        deleted -> Bool,
        chunk_ids -> Text,
    }
}

diesel::table! {
    chunk_usage (user_id, chunk_id) {
        user_id -> Integer,
        chunk_id -> Text,
        size -> BigInt,
    }
}
