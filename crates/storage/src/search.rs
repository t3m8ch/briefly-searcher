//! Снимок статей для локального поискового индекса.

use chrono::{DateTime, Utc};

use crate::{Error, Storage};

pub struct SearchArticle {
    pub id: i64,
    pub title: Option<String>,
    pub search_text: String,
    pub published_at: DateTime<Utc>,
}

pub struct ArticlePartLink {
    pub article_id: i64,
    pub message_id: i64,
    pub part_no: Option<i32>,
}

pub struct ArticleForReading {
    pub title: Option<String>,
    pub search_text: String,
    pub status: String,
    pub published_at: DateTime<Utc>,
}

impl Storage {
    pub async fn article_part_links(&self, ids: &[i64]) -> Result<Vec<ArticlePartLink>, Error> {
        Ok(sqlx::query_as!(
            ArticlePartLink,
            "SELECT article_id, message_id, part_no FROM posts
             WHERE article_id = ANY($1) ORDER BY article_id, part_no, message_id",
            ids
        )
        .fetch_all(&self.pool)
        .await?)
    }

    pub async fn article_for_reading(&self, id: i64) -> Result<Option<ArticleForReading>, Error> {
        Ok(sqlx::query_as!(
            ArticleForReading,
            "SELECT title, search_text, status, published_at FROM articles WHERE id = $1",
            id
        )
        .fetch_optional(&self.pool)
        .await?)
    }

    pub async fn load_articles_for_index(&self) -> Result<Vec<SearchArticle>, Error> {
        Ok(sqlx::query_as!(
            SearchArticle,
            "SELECT id, title, search_text, published_at FROM articles ORDER BY id"
        )
        .fetch_all(&self.pool)
        .await?)
    }
}
