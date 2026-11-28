mod common;

use mediafusion_api::db::{
    StreamType, UserId, UserRole,
    telegram::{create_telegram_user_forward, get_telegram_user_forward},
};

#[tokio::test]
async fn new_telegram_forward_has_timestamp_and_is_reused() {
    let pool = common::test_pool().await;
    mediafusion_api::migrate::run(pool).await.unwrap();

    let fixture_id = uuid::Uuid::new_v4().to_string();
    let mut fixtures = pool.begin().await.unwrap();
    let user_id: UserId = sqlx::query_scalar(
        r#"INSERT INTO users (
            uuid, email, role, is_verified, is_active, contribution_points,
            metadata_edits_approved, stream_edits_approved, contribution_level,
            contribute_anonymously, uploads_restricted, created_at
        ) VALUES ($1, $2, $3, true, true, 0, 0, 0, 'new', false, false, NOW())
        RETURNING id"#,
    )
    .bind(&fixture_id)
    .bind(format!("{fixture_id}@example.test"))
    .bind(UserRole::User)
    .fetch_one(&mut *fixtures)
    .await
    .unwrap();
    let (stream_id, telegram_stream_id): (i32, i32) = sqlx::query_as(
        r#"WITH parent AS (
            INSERT INTO stream (
                stream_type, name, source, is_active, is_blocked, is_public, playback_count,
                is_remastered, is_upscaled, is_proper, is_repack, is_extended, is_complete,
                is_dubbed, is_subbed, created_at
            ) VALUES ($1, 'Video.mkv', 'test', true, false, true, 0,
                false, false, false, false, false, false, false, false, NOW())
            RETURNING id
        )
        INSERT INTO telegram_stream (stream_id, chat_id, message_id)
        SELECT id, $2, 42 FROM parent
        RETURNING stream_id, id"#,
    )
    .bind(StreamType::Telegram)
    .bind(&fixture_id)
    .fetch_one(&mut *fixtures)
    .await
    .unwrap();
    fixtures.commit().await.unwrap();

    let telegram_stream_id = i64::from(telegram_stream_id);
    let inserted =
        create_telegram_user_forward(pool, telegram_stream_id, user_id, 3_000_000_000, "123", 17)
            .await;
    let existing = get_telegram_user_forward(pool, telegram_stream_id, user_id).await;
    let retry =
        create_telegram_user_forward(pool, telegram_stream_id, user_id, 3_000_000_000, "123", 18)
            .await;

    sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(user_id)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM stream WHERE id = $1")
        .bind(stream_id)
        .execute(pool)
        .await
        .unwrap();

    let inserted = inserted.expect("insert a new forward with a non-null timestamp");
    let existing = existing.expect("read back the forward");
    let retry = retry.expect("reuse the forward on conflict");
    assert_eq!(inserted.forwarded_message_id, 17);
    assert_eq!(existing.id, inserted.id);
    assert_eq!(retry.id, inserted.id);
    assert_eq!(retry.forwarded_message_id, 17);
    assert_eq!(retry.created_at, inserted.created_at);
}
