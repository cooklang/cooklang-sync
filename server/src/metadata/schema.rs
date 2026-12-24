// @generated automatically by Diesel CLI.

diesel::table! {
    file_records (id) {
        id -> Integer,
        user_id -> Integer,
        path -> Text,
        deleted -> Bool,
        chunk_ids -> Text,
        created_at -> Nullable<BigInt>,
    }
}

diesel::table! {
    accounts (user_id) {
        user_id -> Integer,
        chunks_moved -> Bool,
        stored_bytes -> BigInt,
        record_bytes -> BigInt,
    }
}
