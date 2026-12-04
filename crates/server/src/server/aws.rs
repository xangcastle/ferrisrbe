//! Signed calls to the AWS APIs the leader drives: EKS, Auto Scaling, EC2 and
//! the Price List, with the credentials `object_store` resolves from the
//! standard `AWS_*` environment, IRSA included.

use std::time::Duration;

use object_store::aws::{AmazonS3Builder, AmazonS3ConfigKey, AwsAuthorizer, AwsCredentialProvider};
use object_store::client::{HttpRequest, HttpRequestBody};
use reqwest::header::{HeaderName, HeaderValue, CONTENT_TYPE};
use reqwest::{Method, StatusCode};

/// Region of the Price List API endpoint that serves every region's prices.
const PRICING_REGION: &str = "us-east-1";

/// The region the EKS, Auto Scaling and EC2 calls go to. None is assumed:
/// a cluster outside the assumed one would get every call refused.
fn region(configured: Option<String>) -> anyhow::Result<String> {
    configured.filter(|region| !region.is_empty()).ok_or_else(|| {
        anyhow::anyhow!("AWS_REGION is not set: the node autoscaler and the spot metrics need the cluster's region")
    })
}

pub(crate) struct Aws {
    http: reqwest::Client,
    credentials: AwsCredentialProvider,
    pub(crate) region: String,
}

impl Aws {
    /// Region and credentials from the standard `AWS_*` environment, IRSA
    /// included. object_store exposes that credential chain only through an
    /// S3 store, so one is built for a bucket that is never used.
    pub(crate) fn from_env() -> anyhow::Result<Self> {
        let builder = AmazonS3Builder::from_env();
        let region = region(builder.get_config_value(&AmazonS3ConfigKey::Region))?;
        let store = builder.with_bucket_name("ferrisrbe-autoscaler").build()?;
        Ok(Self {
            http: rbe_tls_roots::http_client_builder()
                .timeout(Duration::from_secs(10))
                .build()?,
            credentials: store.credentials().clone(),
            region,
        })
    }

    pub(crate) async fn call(
        &self,
        service: &str,
        method: Method,
        url: String,
        body: Option<(&str, String)>,
    ) -> anyhow::Result<(StatusCode, String)> {
        let (content_type, body) = body.unzip();
        let headers: Vec<(HeaderName, &str)> = content_type
            .map(|c| (CONTENT_TYPE, c))
            .into_iter()
            .collect();
        self.send(
            service,
            &self.region,
            method,
            url,
            &headers,
            body.unwrap_or_default(),
        )
        .await
    }

    /// One call to a query API (`autoscaling`, `ec2`) of this region,
    /// returning its XML response.
    pub(crate) async fn query(&self, service: &str, form: String) -> anyhow::Result<String> {
        let action = form
            .split('&')
            .next()
            .and_then(|a| a.strip_prefix("Action="))
            .unwrap_or_default()
            .to_string();
        let (status, body) = self
            .call(
                service,
                Method::POST,
                format!("https://{service}.{}.amazonaws.com/", self.region),
                Some(("application/x-www-form-urlencoded; charset=utf-8", form)),
            )
            .await?;
        anyhow::ensure!(status.is_success(), "{action}: {status} {body}");
        Ok(body)
    }

    /// One `GetProducts` call to the Price List API.
    pub(crate) async fn pricing(&self, request: serde_json::Value) -> anyhow::Result<String> {
        let (status, body) = self
            .send(
                "pricing",
                PRICING_REGION,
                Method::POST,
                format!("https://api.pricing.{PRICING_REGION}.amazonaws.com/"),
                &[
                    (CONTENT_TYPE, "application/x-amz-json-1.1"),
                    (
                        HeaderName::from_static("x-amz-target"),
                        "AWSPriceListService.GetProducts",
                    ),
                ],
                request.to_string(),
            )
            .await?;
        anyhow::ensure!(status.is_success(), "GetProducts: {status} {body}");
        Ok(body)
    }

    async fn send(
        &self,
        service: &str,
        region: &str,
        method: Method,
        url: String,
        headers: &[(HeaderName, &str)],
        body: String,
    ) -> anyhow::Result<(StatusCode, String)> {
        let credential = self.credentials.get_credential().await?;
        let mut request = HttpRequest::new(HttpRequestBody::from(body.clone()));
        *request.method_mut() = method.clone();
        *request.uri_mut() = url.parse()?;
        for (name, value) in headers {
            request
                .headers_mut()
                .insert(name.clone(), HeaderValue::from_str(value)?);
        }
        AwsAuthorizer::new(&credential, service, region).authorize(&mut request, None);
        let response = self
            .http
            .request(method, url)
            .headers(request.headers().clone())
            .body(body)
            .send()
            .await?;
        let status = response.status();
        Ok((status, response.text().await.unwrap_or_default()))
    }
}

/// The text of the first `<tag>` element of `xml`, entities decoded.
pub(crate) fn xml_text(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = start + xml[start..].find(&format!("</{tag}>"))?;
    Some(
        xml[start..end]
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&"),
    )
}

/// The `<item>` elements of the first `<list>` element of `xml`, each with
/// its own nested `<item>` elements kept inside it.
pub(crate) fn xml_items<'a>(xml: &'a str, list: &str, item: &str) -> Vec<&'a str> {
    let (open_list, close_list) = (format!("<{list}>"), format!("</{list}>"));
    let Some(start) = xml.find(&open_list).map(|i| i + open_list.len()) else {
        return Vec::new();
    };
    let end = xml[start..]
        .find(&close_list)
        .map_or(xml.len(), |i| start + i);
    let (open, close) = (format!("<{item}>"), format!("</{item}>"));
    let body = &xml[start..end];
    let mut items = Vec::new();
    let mut at = 0;
    while let Some(first) = body[at..].find(&open).map(|i| at + i) {
        let mut depth = 0usize;
        let mut cursor = first;
        loop {
            let next_open = body[cursor..].find(&open).map(|i| cursor + i);
            let Some(next_close) = body[cursor..].find(&close).map(|i| cursor + i) else {
                return items;
            };
            match next_open {
                Some(o) if o < next_close => {
                    depth += 1;
                    cursor = o + open.len();
                }
                _ => {
                    depth -= 1;
                    cursor = next_close + close.len();
                    if depth == 0 {
                        items.push(&body[first + open.len()..next_close]);
                        break;
                    }
                }
            }
        }
        at = cursor;
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_region_is_assumed() {
        let error = region(None).unwrap_err().to_string();
        assert!(error.contains("AWS_REGION"), "{error}");
        assert!(region(Some(String::new())).is_err());
        assert_eq!(region(Some("eu-west-1".into())).unwrap(), "eu-west-1");
    }

    #[test]
    fn items_keep_their_nested_items_and_skip_other_lists() {
        let xml = "<R><Tags><member><Key>a</Key></member></Tags>\
                   <Instances><member><Id>i-1</Id><Sub><member>x</member></Sub></member>\
                   <member><Id>i-2</Id></member></Instances></R>";
        let items = xml_items(xml, "Instances", "member");
        assert_eq!(items.len(), 2);
        assert_eq!(xml_text(items[0], "Id").as_deref(), Some("i-1"));
        assert!(items[0].contains("<Sub><member>x</member></Sub>"));
        assert_eq!(xml_text(items[1], "Id").as_deref(), Some("i-2"));
        assert!(xml_items(xml, "Missing", "member").is_empty());
    }

    #[test]
    fn text_decodes_entities() {
        assert_eq!(
            xml_text(
                "<Details>{&quot;a&quot;:&quot;b &amp; c&quot;}</Details>",
                "Details"
            )
            .as_deref(),
            Some("{\"a\":\"b & c\"}")
        );
    }
}
