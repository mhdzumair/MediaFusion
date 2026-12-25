mod common;

use mediafusion_api::scrapers::media_resolve::resolve_fighting_media;

#[tokio::test]
async fn fighting_events_get_their_brand_genre() {
    let _db = common::lock_db_tests().await;
    let pool = common::test_pool().await;
    let http = reqwest::Client::new();

    for (title, media_type, expected) in [
        ("UFC 9335 Genretest vs Lopes", "movie", vec!["UFC"]),
        ("WWE Genretest Rumble 9335", "movie", vec!["WWE"]),
        ("WWE Genretest Weekly", "series", vec!["WWE"]),
        ("Bellator 9335 Genretest", "movie", vec![]),
    ] {
        let media_id = resolve_fighting_media(
            pool, &http, title, None, media_type, "fighting", None, false,
        )
        .await
        .expect("media is created");

        let genres: Vec<String> = sqlx::query_scalar(
            "SELECT g.name FROM genre g
             JOIN media_genre_link mgl ON mgl.genre_id = g.id
             JOIN genre_media_type gmt ON gmt.genre_id = g.id AND gmt.media_type = $2
             WHERE mgl.media_id = $1",
        )
        .bind(media_id)
        .bind(media_type)
        .fetch_all(pool)
        .await
        .expect("fetch genres");

        sqlx::query("DELETE FROM media WHERE id = $1")
            .bind(media_id)
            .execute(pool)
            .await
            .expect("delete media");

        assert_eq!(genres, expected, "{title}");
    }
}
