//! The two ways a request with no user content is made: a model file and an
//! update file. They build the body and the `system` approval themselves;
//! nothing outside this crate can.

use http::header::{HeaderMap, HeaderValue, RANGE};
use http::Method;
use url::Url;

use crate::approval::{ApprovalToken, Initiator};
use crate::body::{DataClasses, OutboundBody};
use crate::broker::{EgressBroker, EgressRequest, Response};
use crate::error::EgressError;
use crate::purpose::Purpose;

impl EgressBroker {
    /// GETs a model file named by the signed manifest, from byte `offset`
    /// when it is above zero. Allowed while Offline mode is on when the user
    /// started it.
    ///
    /// # Errors
    ///
    /// As [`EgressBroker::request`].
    pub async fn model_download(
        &self,
        url: &Url,
        offset: u64,
        initiator: Initiator,
    ) -> Result<Response, EgressError> {
        let mut headers = HeaderMap::new();
        if offset > 0 {
            let mut range = String::from("bytes=");
            range.push_str(&offset.to_string());
            range.push('-');
            let value = HeaderValue::from_str(&range)
                .map_err(|_| EgressError::RequestRefused("the range could not be built"))?;
            headers.insert(RANGE, value);
        }
        self.download(Purpose::ModelDownload, url, headers, initiator).await
    }

    /// GETs the update manifest or an update package from the updater host.
    /// Allowed while Offline mode is on when the user started it ("Check for
    /// updates", "Install").
    ///
    /// # Errors
    ///
    /// As [`EgressBroker::request`].
    pub async fn update_fetch(
        &self,
        url: &Url,
        initiator: Initiator,
    ) -> Result<Response, EgressError> {
        self.download(Purpose::UpdateCheck, url, HeaderMap::new(), initiator).await
    }

    async fn download(
        &self,
        purpose: Purpose,
        url: &Url,
        headers: HeaderMap,
        initiator: Initiator,
    ) -> Result<Response, EgressError> {
        let body = OutboundBody::empty();
        let approval = ApprovalToken::system(initiator, &body);
        self.request(EgressRequest {
            purpose,
            method: Method::GET,
            url: url.clone(),
            headers,
            body,
            data_classes: DataClasses::NONE,
            approval,
        })
        .await
    }
}
