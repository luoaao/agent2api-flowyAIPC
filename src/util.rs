//! 通用小工具：JWT 过期时间解析。

/// 解析 JWT 载荷里的 exp（秒）并换算成毫秒；解析不出返回 None。
pub fn jwt_exp_ms(token: &str) -> Option<i64> {
    use base64::Engine;
    let payload = token.split('.').nth(1)?;
    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let data = engine
        .decode(payload)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(payload))
        .ok()?;
    let value: serde_json::Value = serde_json::from_slice(&data).ok()?;
    value["exp"].as_i64().map(|exp| exp.saturating_mul(1000))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_bad_jwt() {
        assert_eq!(jwt_exp_ms("not-a-jwt"), None);
    }
}
