//! Снимок статей для локального поискового индекса.

use chrono::{DateTime, Utc};

use crate::{Error, Storage};

pub struct SearchArticle {
    pub id: i64,
    pub title: Option<String>,
    pub search_text: String,
    pub published_at: DateTime<Utc>,
}

impl Storage {
    pub async fn load_articles_for_index(&self) -> Result<Vec<SearchArticle>, Error> {
        Ok(sqlx::query_as!(
            SearchArticle,
            "SELECT id, title, search_text, published_at FROM articles ORDER BY id"
        )
        .fetch_all(&self.pool)
        .await?)
    }
}
