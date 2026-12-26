use super::*;

impl super::AnalyticsQueryEngine {
    pub async fn conversion_rate(
        &self,
        index_name: &str,
        start_date: &str,
        end_date: &str,
    ) -> Result<serde_json::Value, String> {
        self.search_event_rate(
            index_name,
            start_date,
            end_date,
            "conversion",
            None,
            "conversionCount",
        )
        .await
    }

    /// Conversion rate filtered by a conversion event subtype.
    ///
    /// Accepted subtypes: `addToCart`, `purchase`.
    pub async fn conversion_rate_for_subtype(
        &self,
        index_name: &str,
        start_date: &str,
        end_date: &str,
        event_subtype: &str,
    ) -> Result<serde_json::Value, String> {
        let count_field_name = match event_subtype {
            "addToCart" => "addToCartCount",
            "purchase" => "purchaseCount",
            _ => return Err("eventSubtype must be addToCart or purchase".to_string()),
        };
        self.search_event_rate(
            index_name,
            start_date,
            end_date,
            "conversion",
            Some(event_subtype),
            count_field_name,
        )
        .await
    }

    /// Count attributed events separately from tracked searches with at least one event.
    pub(super) async fn search_event_rate(
        &self,
        index_name: &str,
        start_date: &str,
        end_date: &str,
        event_type: &str,
        event_subtype: Option<&str>,
        count_field_name: &str,
    ) -> Result<serde_json::Value, String> {
        let start_ms = date_to_start_ms(start_date)?;
        let end_ms = date_to_end_ms(end_date)?;

        let ctx = self
            .create_session_with_searches_and_events(index_name)
            .await?;
        let searches = self.query_rows_or_empty(&ctx, &format!(
            "SELECT query_id, timestamp_ms FROM searches WHERE timestamp_ms >= {start_ms} AND timestamp_ms <= {end_ms} AND query_id IS NOT NULL"
        )).await?;
        let tracked: HashMap<_, _> = searches
            .iter()
            .filter_map(|row| {
                Some((
                    row["query_id"].as_str()?.to_owned(),
                    row["timestamp_ms"].as_i64()? / 86_400_000 * 86_400_000,
                ))
            })
            .collect();
        let tracked_searches = tracked.len() as i64;
        let subtype_filter = event_subtype
            .map(|s| format!(" AND event_subtype = '{}'", sanitize_sql_eq(s)))
            .unwrap_or_default();
        let events = self.query_rows_or_empty(&ctx, &format!(
            "SELECT query_id, object_data, value, timestamp_ms FROM events WHERE timestamp_ms >= {start_ms} AND timestamp_ms <= {end_ms} AND event_type = '{event_type}'{subtype_filter}"
        )).await?;
        let converted: HashSet<_> = events
            .iter()
            .flat_map(row_query_ids)
            .filter(|qid| tracked.contains_key(qid))
            .collect();
        let mut conversion_count = 0_i64;
        let mut daily_events = HashMap::<i64, i64>::new();
        for event in &events {
            let query_ids = row_query_ids(event);
            let count_event = if event_type == "click" {
                !query_ids.is_empty()
            } else {
                query_ids.iter().any(|qid| tracked.contains_key(qid))
            };
            if count_event {
                conversion_count += 1;
                let day = event["timestamp_ms"].as_i64().unwrap_or(0) / 86_400_000 * 86_400_000;
                *daily_events.entry(day).or_default() += 1;
            }
        }
        let mut daily_searches = std::collections::BTreeMap::<i64, i64>::new();
        let mut daily_convs = HashMap::<i64, i64>::new();
        for (qid, day) in &tracked {
            *daily_searches.entry(*day).or_default() += 1;
            if converted.contains(qid) {
                *daily_convs.entry(*day).or_default() += 1;
            }
        }

        for day in daily_events.keys() {
            daily_searches.entry(*day).or_default();
        }

        let dates: Vec<serde_json::Value> = daily_searches
            .iter()
            .map(|(&ms, &tracked)| {
                let convs = daily_convs.get(&ms).copied().unwrap_or(0);

                let mut day_entry = serde_json::Map::new();
                day_entry.insert("date".to_string(), serde_json::json!(ms_to_date_string(ms)));
                day_entry.insert("rate".to_string(), rounded_rate_or_null(convs, tracked));
                day_entry.insert(
                    super::super::merge::RATE_SEARCH_COUNT.to_owned(),
                    serde_json::json!(convs),
                );
                day_entry.insert(
                    count_field_name.to_string(),
                    serde_json::json!(daily_events.get(&ms).copied().unwrap_or(0)),
                );
                day_entry.insert("trackedSearchCount".to_string(), serde_json::json!(tracked));

                serde_json::Value::Object(day_entry)
            })
            .collect();

        let mut result = serde_json::Map::new();
        result.insert(
            super::super::merge::RATE_SEARCH_COUNT.to_owned(),
            serde_json::json!(converted.len()),
        );
        result.insert(
            "rate".to_string(),
            rounded_rate_or_null(converted.len() as i64, tracked_searches),
        );
        result.insert(
            count_field_name.to_string(),
            serde_json::json!(conversion_count),
        );
        result.insert(
            "trackedSearchCount".to_string(),
            serde_json::json!(tracked_searches),
        );
        result.insert("dates".to_string(), serde_json::json!(dates));

        Ok(serde_json::Value::Object(result))
    }

    /// Revenue from purchase conversion events, grouped by currency.
    ///
    /// Returns `{ "currencies": { "USD": { "currency": "USD", "revenue": 123.45 }, ... },
    ///            "dates": [{ "date": "YYYY-MM-DD", "currencies": { ... } }, ...] }`
    pub async fn revenue(
        &self,
        index_name: &str,
        start_date: &str,
        end_date: &str,
    ) -> Result<serde_json::Value, String> {
        let start_ms = date_to_start_ms(start_date)?;
        let end_ms = date_to_end_ms(end_date)?;

        let events_ctx = self.create_session_with_events(index_name).await?;

        // Aggregate totals by currency
        let agg_sql = format!(
            "SELECT currency, SUM(COALESCE(attributed_value, CASE WHEN query_id IS NOT NULL THEN value END)) as revenue \
             FROM events \
             WHERE timestamp_ms >= {} AND timestamp_ms <= {} \
               AND event_type = 'conversion' AND event_subtype = 'purchase' \
               AND (value IS NOT NULL OR attributed_value IS NOT NULL) AND currency IS NOT NULL \
             GROUP BY currency",
            start_ms, end_ms
        );
        let agg_rows = match events_ctx.sql(&agg_sql).await {
            Ok(df) => {
                let batches = df
                    .collect()
                    .await
                    .map_err(|e| format!("Exec error: {}", e))?;
                batches_to_json(&batches)?
            }
            Err(_) => Vec::new(),
        };

        let mut currencies = serde_json::Map::new();
        for row in &agg_rows {
            if let (Some(currency), Some(revenue)) = (
                row.get("currency").and_then(|v| v.as_str()),
                row.get("revenue").and_then(|v| v.as_f64()),
            ) {
                currencies.insert(
                    currency.to_string(),
                    serde_json::json!({ "currency": currency, "revenue": revenue }),
                );
            }
        }

        // Daily breakdown by (day, currency)
        let daily_sql = format!(
            "SELECT CAST(timestamp_ms / 86400000 * 86400000 AS BIGINT) as day_ms, \
             currency, SUM(COALESCE(attributed_value, CASE WHEN query_id IS NOT NULL THEN value END)) as revenue \
             FROM events \
             WHERE timestamp_ms >= {} AND timestamp_ms <= {} \
               AND event_type = 'conversion' AND event_subtype = 'purchase' \
               AND (value IS NOT NULL OR attributed_value IS NOT NULL) AND currency IS NOT NULL \
             GROUP BY day_ms, currency \
             ORDER BY day_ms",
            start_ms, end_ms
        );
        let daily_rows = match events_ctx.sql(&daily_sql).await {
            Ok(df) => {
                let batches = df
                    .collect()
                    .await
                    .map_err(|e| format!("Exec error: {}", e))?;
                batches_to_json(&batches)?
            }
            Err(_) => Vec::new(),
        };

        // Group daily rows by day_ms
        let mut daily_map: std::collections::BTreeMap<
            i64,
            serde_json::Map<String, serde_json::Value>,
        > = std::collections::BTreeMap::new();
        for row in &daily_rows {
            if let (Some(day_ms), Some(currency), Some(revenue)) = (
                row.get("day_ms").and_then(|v| v.as_i64()),
                row.get("currency").and_then(|v| v.as_str()),
                row.get("revenue").and_then(|v| v.as_f64()),
            ) {
                let day_currencies = daily_map.entry(day_ms).or_default();
                day_currencies.insert(
                    currency.to_string(),
                    serde_json::json!({ "currency": currency, "revenue": revenue }),
                );
            }
        }

        let dates: Vec<serde_json::Value> = daily_map
            .into_iter()
            .map(|(day_ms, day_currencies)| {
                serde_json::json!({
                    "date": ms_to_date_string(day_ms),
                    "currencies": serde_json::Value::Object(day_currencies),
                })
            })
            .collect();

        Ok(serde_json::json!({
            "currencies": serde_json::Value::Object(currencies),
            "dates": dates,
        }))
    }
}
