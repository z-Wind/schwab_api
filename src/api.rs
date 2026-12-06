//! Structs and utilities for handling API methods.

mod endpoints;
pub mod market_data;
pub mod parameter;
pub mod trader;

use reqwest::{Client, RequestBuilder, Response};
use serde::de::DeserializeOwned;
use std::fs;
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::instrument;

use crate::token::Tokener;
use crate::{error::Error, model};
use parameter::{Market, Projection, TransactionType};

/// Interacting with the Schwab API.
///
/// Every `get_*`/`post_*`/... method takes the access token when it builds the request, not
/// when the request is sent. Send a request soon after building it: one built long before
/// (the access token lives about 25 minutes) is sent with a token that may have expired.
#[derive(Debug)]
pub struct Api<T: Tokener> {
    pub tokener: T,
    client: Client,
}

impl<T: Tokener> Api<T> {
    /// Create API Struct
    #[instrument(skip(tokener, client))]
    pub async fn new(tokener: T, client: Client) -> Result<Self, Error> {
        tracing::info!("initializing Schwab API client");
        tokener.get_access_token().await?;
        Ok(Api { tokener, client })
    }

    #[instrument(skip(self), fields(symbol_count = symbols.len()))]
    pub async fn get_quotes(
        &self,
        symbols: Vec<String>,
    ) -> Result<market_data::GetQuotesRequest, Error> {
        tracing::debug!("building multi-quote request");
        let access_token = self.tokener.get_access_token().await?;

        Ok(market_data::GetQuotesRequest::new(
            &self.client,
            access_token,
            symbols,
        ))
    }

    #[instrument(skip(self), fields(symbol = %symbol))]
    pub async fn get_quote(&self, symbol: String) -> Result<market_data::GetQuoteRequest, Error> {
        tracing::debug!("building quote request");
        let access_token = self.tokener.get_access_token().await?;

        Ok(market_data::GetQuoteRequest::new(
            &self.client,
            access_token,
            symbol,
        ))
    }

    #[instrument(skip(self), fields(symbol = %symbol))]
    pub async fn get_option_chains(
        &self,
        symbol: String,
    ) -> Result<market_data::GetOptionChainsRequest, Error> {
        tracing::debug!("building option chains request");
        let access_token = self.tokener.get_access_token().await?;

        Ok(market_data::GetOptionChainsRequest::new(
            &self.client,
            access_token,
            symbol,
        ))
    }

    #[instrument(skip(self), fields(symbol = %symbol))]
    pub async fn get_option_expiration_chain(
        &self,
        symbol: String,
    ) -> Result<market_data::GetOptionExpirationChainRequest, Error> {
        tracing::debug!("building option expiration chain request");
        let access_token = self.tokener.get_access_token().await?;

        Ok(market_data::GetOptionExpirationChainRequest::new(
            &self.client,
            access_token,
            symbol,
        ))
    }

    #[instrument(skip(self), fields(symbol = %symbol))]
    pub async fn get_price_history(
        &self,
        symbol: String,
    ) -> Result<market_data::GetPriceHistoryRequest, Error> {
        tracing::debug!("building price history request");
        let access_token = self.tokener.get_access_token().await?;

        Ok(market_data::GetPriceHistoryRequest::new(
            &self.client,
            access_token,
            symbol,
        ))
    }

    /// `symbol`
    ///
    /// Index Symbol
    ///
    /// Available values : `$DJI`, `$COMPX`, `$SPX`, `NYSE`, `NASDAQ`, `OTCBB`, `INDEX_ALL`, `EQUITY_ALL`, `OPTION_ALL`, `OPTION_PUT`, `OPTION_CALL`
    ///
    /// Example : `$DJI`
    #[instrument(skip(self), fields(symbol = %symbol))]
    pub async fn get_movers(&self, symbol: String) -> Result<market_data::GetMoversRequest, Error> {
        tracing::debug!("building movers request");
        let access_token = self.tokener.get_access_token().await?;

        Ok(market_data::GetMoversRequest::new(
            &self.client,
            access_token,
            symbol,
        ))
    }

    /// `markets`
    ///
    /// List of markets
    ///
    /// Available values : `equity`, `option`, `bond`, `future`, `forex`
    #[instrument(skip(self), fields(market_count = markets.len()))]
    pub async fn get_markets(
        &self,
        markets: Vec<Market>,
    ) -> Result<market_data::GetMarketsRequest, Error> {
        tracing::debug!("building markets request");
        let access_token = self.tokener.get_access_token().await?;

        Ok(market_data::GetMarketsRequest::new(
            &self.client,
            access_token,
            markets,
        ))
    }

    /// `market_id`
    ///
    /// Available values : `equity`, `option`, `bond`, `future`, `forex`
    #[instrument(skip(self), fields(market_id = ?market_id))]
    pub async fn get_market(
        &self,
        market_id: Market,
    ) -> Result<market_data::GetMarketRequest, Error> {
        tracing::debug!("building market request");
        let access_token = self.tokener.get_access_token().await?;

        Ok(market_data::GetMarketRequest::new(
            &self.client,
            access_token,
            market_id,
        ))
    }

    /// `projection`
    ///
    /// search by
    ///
    /// Available values : `symbol-search`, `symbol-regex`, `desc-search`, `desc-regex`, `search`, `fundamental`
    #[instrument(skip(self), fields(symbol = %symbol, projection = ?projection))]
    pub async fn get_instruments(
        &self,
        symbol: String,
        projection: Projection,
    ) -> Result<market_data::GetInstrumentsRequest, Error> {
        tracing::debug!("building instruments search request");
        let access_token = self.tokener.get_access_token().await?;

        Ok(market_data::GetInstrumentsRequest::new(
            &self.client,
            access_token,
            symbol,
            projection,
        ))
    }

    /// `cusip_id`
    ///
    /// cusip of a security
    #[instrument(skip(self), fields(cusip_id = %cusip_id))]
    pub async fn get_instrument(
        &self,
        cusip_id: String,
    ) -> Result<market_data::GetInstrumentRequest, Error> {
        tracing::debug!("building instrument request");
        let access_token = self.tokener.get_access_token().await?;

        Ok(market_data::GetInstrumentRequest::new(
            &self.client,
            access_token,
            cusip_id,
        ))
    }

    #[instrument(skip(self))]
    pub async fn get_account_numbers(&self) -> Result<trader::GetAccountNumbersRequest, Error> {
        tracing::debug!("building account numbers request");
        let access_token = self.tokener.get_access_token().await?;

        Ok(trader::GetAccountNumbersRequest::new(
            &self.client,
            access_token,
        ))
    }

    #[instrument(skip(self))]
    pub async fn get_accounts(&self) -> Result<trader::GetAccountsRequest, Error> {
        tracing::debug!("building accounts request");
        let access_token = self.tokener.get_access_token().await?;

        Ok(trader::GetAccountsRequest::new(&self.client, access_token))
    }

    #[instrument(skip(self, account_number))]
    pub async fn get_account(
        &self,
        account_number: String,
    ) -> Result<trader::GetAccountRequest, Error> {
        tracing::debug!("building account request");
        let access_token = self.tokener.get_access_token().await?;

        Ok(trader::GetAccountRequest::new(
            &self.client,
            access_token,
            account_number,
        ))
    }

    /// `from_entered_time`
    ///
    /// Specifies that no orders entered before this time should be returned.
    ///
    /// Date must be within 60 days from today's date.
    ///
    /// `to_entered_time`
    ///
    /// Specifies that no orders entered after this time should be returned.
    #[instrument(skip(self, account_number))]
    pub async fn get_account_orders(
        &self,
        account_number: String,
        from_entered_time: chrono::DateTime<chrono::Utc>,
        to_entered_time: chrono::DateTime<chrono::Utc>,
    ) -> Result<trader::GetAccountOrdersRequest, Error> {
        tracing::debug!("building account orders request");
        let access_token = self.tokener.get_access_token().await?;

        Ok(trader::GetAccountOrdersRequest::new(
            &self.client,
            access_token,
            account_number,
            from_entered_time,
            to_entered_time,
        ))
    }

    /// `account_number`
    ///
    /// The encrypted ID of the account
    #[instrument(skip(self, account_number, body))]
    pub async fn post_account_order(
        &self,
        account_number: String,
        body: model::OrderRequest,
    ) -> Result<trader::PostAccountOrderRequest, Error> {
        tracing::debug!("building post order request");
        let access_token = self.tokener.get_access_token().await?;

        Ok(trader::PostAccountOrderRequest::new(
            &self.client,
            access_token,
            account_number,
            body,
        ))
    }

    /// `account_number`
    ///
    /// The encrypted ID of the account
    ///
    /// `order_id`
    ///
    /// The ID of the order being retrieved.
    #[instrument(skip(self, account_number))]
    pub async fn get_account_order(
        &self,
        account_number: String,
        order_id: i64,
    ) -> Result<trader::GetAccountOrderRequest, Error> {
        tracing::debug!("building get account order request");
        let access_token = self.tokener.get_access_token().await?;

        Ok(trader::GetAccountOrderRequest::new(
            &self.client,
            access_token,
            account_number,
            order_id,
        ))
    }

    /// `account_number`
    ///
    /// The encrypted ID of the account
    ///
    /// `order_id`
    ///
    /// The ID of the order being retrieved.
    #[instrument(skip(self, account_number))]
    pub async fn delete_account_order(
        &self,
        account_number: String,
        order_id: i64,
    ) -> Result<trader::DeleteAccountOrderRequest, Error> {
        tracing::debug!("building delete order request");
        let access_token = self.tokener.get_access_token().await?;

        Ok(trader::DeleteAccountOrderRequest::new(
            &self.client,
            access_token,
            account_number,
            order_id,
        ))
    }

    /// `account_number`
    ///
    /// The encrypted ID of the account
    ///
    /// `order_id`
    ///
    /// The ID of the order being retrieved.
    #[instrument(skip(self, account_number, body))]
    pub async fn put_account_order(
        &self,
        account_number: String,
        order_id: i64,
        body: model::OrderRequest,
    ) -> Result<trader::PutAccountOrderRequest, Error> {
        tracing::debug!("building update order request");
        let access_token = self.tokener.get_access_token().await?;

        Ok(trader::PutAccountOrderRequest::new(
            &self.client,
            access_token,
            account_number,
            order_id,
            body,
        ))
    }

    /// `from_entered_time`
    ///
    /// Specifies that no orders entered before this time should be returned.
    ///
    /// Date must be within 60 days from today's date.
    ///
    /// `to_entered_time`
    ///
    /// Specifies that no orders entered after this time should be returned.
    #[instrument(skip(self))]
    pub async fn get_accounts_orders(
        &self,
        from_entered_time: chrono::DateTime<chrono::Utc>,
        to_entered_time: chrono::DateTime<chrono::Utc>,
    ) -> Result<trader::GetAccountsOrdersRequest, Error> {
        tracing::debug!("building accounts orders request");
        let access_token = self.tokener.get_access_token().await?;

        Ok(trader::GetAccountsOrdersRequest::new(
            &self.client,
            access_token,
            from_entered_time,
            to_entered_time,
        ))
    }

    /// `account_number`
    ///
    /// The encrypted ID of the account
    #[instrument(skip(self, account_number, body))]
    pub async fn post_accounts_preview_order(
        &self,
        account_number: String,
        body: model::OrderRequest,
    ) -> Result<trader::PostAccountPreviewOrderRequest, Error> {
        tracing::debug!("building preview order request");
        let access_token = self.tokener.get_access_token().await?;

        Ok(trader::PostAccountPreviewOrderRequest::new(
            &self.client,
            access_token,
            account_number,
            body,
        ))
    }

    /// `account_number`
    ///
    /// The encrypted ID of the account
    ///
    /// `start_date`
    ///
    /// Specifies that no transactions entered before this time should be returned.
    ///
    /// Date must be within 60 days from today's date.
    ///
    /// `end_date`
    ///
    /// Specifies that no transactions entered after this time should be returned.
    ///
    /// `types`
    ///
    /// Only transactions of these types are returned; an empty list means every type.
    ///
    /// Specifies that only transactions of this status should be returned.
    ///
    /// Available values : `TRADE`, `RECEIVE_AND_DELIVER`, `DIVIDEND_OR_INTEREST`, `ACH_RECEIPT`, `ACH_DISBURSEMENT`, `CASH_RECEIPT`, `CASH_DISBURSEMENT`, `ELECTRONIC_FUND`, `WIRE_OUT`, `WIRE_IN`, `JOURNAL`, `MEMORANDUM`, `MARGIN_CALL`, `MONEY_MARKET`, `SMA_ADJUSTMENT`
    #[instrument(skip(self, account_number), fields(transaction_type = ?types))]
    pub async fn get_account_transactions(
        &self,
        account_number: String,
        start_date: chrono::DateTime<chrono::Utc>,
        end_date: chrono::DateTime<chrono::Utc>,
        types: Vec<TransactionType>,
    ) -> Result<trader::GetAccountTransactions, Error> {
        tracing::debug!("building account transactions request");
        let access_token = self.tokener.get_access_token().await?;

        Ok(trader::GetAccountTransactions::new(
            &self.client,
            access_token,
            account_number,
            start_date,
            end_date,
            types,
        ))
    }

    /// `account_number`
    ///
    /// The encrypted ID of the account
    ///
    /// `transaction_id`
    ///
    /// The ID of the transaction being retrieved.
    #[instrument(skip(self, account_number))]
    pub async fn get_account_transaction(
        &self,
        account_number: String,
        transaction_id: i64,
    ) -> Result<trader::GetAccountTransaction, Error> {
        tracing::debug!("building account transaction request");
        let access_token = self.tokener.get_access_token().await?;

        Ok(trader::GetAccountTransaction::new(
            &self.client,
            access_token,
            account_number,
            transaction_id,
        ))
    }

    #[instrument(skip(self))]
    pub async fn get_user_preference(&self) -> Result<trader::GetUserPreferenceRequest, Error> {
        tracing::debug!("building user preference request");
        let access_token = self.tokener.get_access_token().await?;

        Ok(trader::GetUserPreferenceRequest::new(
            &self.client,
            access_token,
        ))
    }
}

/// Where the raw payloads that could not be decoded are kept for debugging.
const RAW_JSON_DIR: &str = "log";

/// Longest part of an unexpected response body that goes into an error message.
const MAX_BODY_IN_ERROR: usize = 300;

/// The error document an endpoint answers with when it fails.
trait ErrorDocument: DeserializeOwned + Into<Error> {
    /// Names the raw payload saved when a body cannot be decoded as this document.
    const NAME: &'static str;
}

impl ErrorDocument for model::ServiceError {
    const NAME: &'static str = "ServiceError";
}

impl ErrorDocument for model::ErrorResponse {
    const NAME: &'static str = "ErrorResponse";
}

/// Sends the request, logging a network failure.
async fn send_request(req: RequestBuilder) -> Result<Response, Error> {
    Ok(req.send().await.inspect_err(|e| {
        tracing::error!(error = %e, "network request failed");
    })?)
}

/// Reads the whole body of a response, logging a failure.
async fn read_body(rsp: Response) -> Result<Vec<u8>, Error> {
    let body = rsp.bytes().await.inspect_err(|e| {
        tracing::error!(error = %e, "failed to buffer response payload");
    })?;
    Ok(body.to_vec())
}

/// Turns a response with a failure status into the error that describes it.
///
/// `E` is the kind of error document the endpoint answers with. A body that is not such a
/// document (a gateway error page, say) still keeps its status in [`Error::HttpStatus`].
async fn failure<E>(rsp: Response) -> Error
where
    E: ErrorDocument,
{
    let status = rsp.status();
    tracing::warn!(%status, "upstream returned error status");

    let body = match read_body(rsp).await {
        Ok(body) => body,
        Err(e) => return e,
    };
    // Some failures (an unknown symbol is a `404`) come without any body: there is nothing to
    // decode, nothing worth saving, and nothing wrong with the response.
    if body.trim_ascii().is_empty() {
        return Error::HttpStatus {
            status,
            body: String::new(),
        };
    }
    match serde_json::from_slice::<E>(&body) {
        Ok(error) => error.into(),
        Err(e) => {
            let text = String::from_utf8_lossy(&body);
            save_raw_json(RAW_JSON_DIR, E::NAME, &text);
            tracing::error!(error = %e, kind = E::NAME, "failed to decode the error response body; raw payload saved");
            Error::HttpStatus {
                status,
                body: text.chars().take(MAX_BODY_IN_ERROR).collect(),
            }
        }
    }
}

/// Decodes a successful response body as `T`, keeping the raw payload when it does not match.
fn decode<T: DeserializeOwned>(model: &str, body: &[u8]) -> Result<T, Error> {
    serde_json::from_slice(body).map_err(|e| {
        save_raw_json(RAW_JSON_DIR, model, &String::from_utf8_lossy(body));
        tracing::error!(
            error = %e,
            line = e.line(),
            col = e.column(),
            "schema mismatch in {model}; raw payload saved for debugging"
        );
        Error::Json(e)
    })
}

/// Sends the request and decodes the answer: `T` on success, the error document `E` (see
/// [`failure`]) otherwise.
async fn fetch<T, E>(req: RequestBuilder, model: &str) -> Result<T, Error>
where
    T: DeserializeOwned,
    E: ErrorDocument,
{
    let rsp = send_request(req).await?;
    let status = rsp.status();
    tracing::debug!(%status, "received response");

    if !status.is_success() {
        return Err(failure::<E>(rsp).await);
    }
    decode(model, &read_body(rsp).await?)
}

/// Keeps a payload that could not be decoded, so the schema mismatch can be investigated.
///
/// The payload may hold account data, so the file is private to the user (`0600` on Unix).
/// This is best effort: a failure here is only logged.
#[instrument(skip(json), fields(model = %model))]
fn save_raw_json(folder: &str, model: &str, json: &str) {
    use std::io::Write;

    if json.trim().is_empty() {
        tracing::warn!("JSON content is empty; skipping file save.");
        return;
    }

    if let Err(e) = fs::create_dir_all(folder) {
        tracing::error!(directory = %folder, error = %e, "Failed to create directory");
        return;
    }

    let formatted_json = serde_json::from_str::<serde_json::Value>(json)
        .and_then(|parsed| serde_json::to_string_pretty(&parsed))
        .unwrap_or_else(|_| json.to_string());

    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let file_path = std::path::Path::new(folder).join(format!("error_{model}_{timestamp}.json"));

    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }

    match options
        .open(&file_path)
        .and_then(|mut file| file.write_all(formatted_json.as_bytes()))
    {
        Ok(()) => tracing::debug!(path = %file_path.display(), "Error JSON saved successfully"),
        Err(e) => tracing::error!(
            path = %file_path.display(),
            error = %e,
            "Failed to save error JSON file"
        ),
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::path::PathBuf;
    use tempfile::tempdir;
    use test_log::test;

    use crate::model::trader::order::ExecutionType;
    use crate::model::trader::order_request::InstrumentRequest;
    use crate::model::trader::preview_order::Instruction;
    use crate::to_number;
    use crate::token::TokenChecker;
    use crate::token::channel_messenger::ChannelMessenger;
    use crate::token::channel_messenger::compound_messenger::CompoundMessenger;
    use crate::token::channel_messenger::local_server::LocalServerMessenger;
    use crate::token::channel_messenger::stdio_messenger::StdioMessenger;

    use super::*;

    async fn client() -> Api<TokenChecker<impl ChannelMessenger>> {
        #[allow(clippy::option_env_unwrap)]
        let key = option_env!("SCHWAB_API_KEY")
            .expect("The environment variable SCHWAB_API_KEY sholud be set")
            .to_string();

        #[allow(clippy::option_env_unwrap)]
        let secret = option_env!("SCHWAB_SECRET")
            .expect("The environment variable SCHWAB_SECRET sholud be set")
            .to_string();

        #[allow(clippy::option_env_unwrap)]
        let callback_url = option_env!("SCHWAB_CALLBACK_URL")
            .expect("The environment variable SCHWAB_CALLBACK_URL sholud be set")
            .to_string();

        let path = dirs::home_dir()
            .expect("home dir")
            .join(".credentials")
            .join("Schwab-rust.json");

        let certs_dir = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/certs"));
        let messenger = CompoundMessenger::new(
            LocalServerMessenger::new(&certs_dir).await.unwrap(),
            StdioMessenger::new(),
        );

        let client = Client::new();
        let token_checker = TokenChecker::new_with_custom_auth(
            path,
            key,
            secret,
            callback_url,
            client.clone(),
            messenger,
        )
        .await
        .unwrap();

        Api::new(token_checker, client).await.unwrap()
    }

    /// A futures symbol that is valid on `today`, so the tests do not rot as contracts expire.
    ///
    /// E-mini S&P 500 expires on the third Friday of March (H), June (M), September (U) and
    /// December (Z). The contract of the next quarterly month that has not started yet is
    /// always still trading.
    fn e_mini_sp500_symbol(today: chrono::NaiveDate) -> String {
        use chrono::Datelike;

        let (mut year, mut month) = (today.year(), today.month() + 1);
        while month % 3 != 0 {
            month += 1;
        }
        if month > 12 {
            year += 1;
            month -= 12;
        }
        let code = match month {
            3 => 'H',
            6 => 'M',
            9 => 'U',
            _ => 'Z',
        };
        format!("/ES{code}{:02}", year % 100)
    }

    #[test]
    fn test_e_mini_sp500_symbol_follows_the_date() {
        let symbol =
            |y, m, d| e_mini_sp500_symbol(chrono::NaiveDate::from_ymd_opt(y, m, d).unwrap());

        assert_eq!(symbol(2026, 12, 5), "/ESH27");
        assert_eq!(symbol(2026, 11, 20), "/ESZ26");
        assert_eq!(symbol(2026, 2, 28), "/ESH26");
        assert_eq!(symbol(2026, 3, 1), "/ESM26");
        assert_eq!(symbol(2026, 9, 30), "/ESZ26");
    }

    #[cfg_attr(
        not(feature = "test_online"),
        ignore = r#"Without the "test_online" feature enabled, to activate it, corresponding SCHWAB_API_KEY, SCHWAB_SECRET and SCHWAB_CALLBACK_URL need to be provided in the environment."#
    )]
    #[test(tokio::test)]
    async fn test_get_quotes() {
        let api = client().await;
        let req = api
            .get_quotes(vec![
                // Bond #unsupported
                //"^IRX".into(),
                // EQUITY
                "AAPL".into(),
                // FOREX
                // https://www.schwab.com/forex/what-is-forex#bcn-table-206441
                "EUR/USD".into(),
                // FUTURE
                // https://help.streetsmart.schwab.com/edge/1.68/Content/Futures%20Symbols.htm
                // '/' + 'root symbol' + 'month code' + 'year code'
                e_mini_sp500_symbol(chrono::Utc::now().date_naive()),
                // FUTURE_OPTION #unsupported
                //"ESZ24.CME".into(),
                // INDEX
                "$SPX".into(),
                // MUTUAL_FUND
                "AAAIX".into(),
                // OPTION
                // Symbol (max. 6 characters) + Yr (YY) + Mo (MM) + Day (DD) + Call or Put (C/P) + Strike Price (#####.###) listed with five digits before the decimal and three digits following the decimal
                // "AAPL  240517C00100000".into(),
                get_option_chain("AAPL".to_string()).await,
            ])
            .await
            .unwrap();
        let rsp = req.send().await.unwrap();
        tracing::debug!(?rsp);
    }

    #[cfg_attr(
        not(feature = "test_online"),
        ignore = r#"Without the "test_online" feature enabled, to activate it, corresponding SCHWAB_API_KEY, SCHWAB_SECRET and SCHWAB_CALLBACK_URL need to be provided in the environment."#
    )]
    #[test(tokio::test)]
    async fn test_get_quote() {
        let symbols = vec![
            // Bond
            // "^IRX".to_string(),
            // EQUITY
            "AAPL".to_string(),
            // FOREX #unsupported
            //"EUR/USD".to_string(),
            // FUTURE #unsupported
            // https://help.streetsmart.schwab.com/edge/1.68/Content/Futures%20Symbols.htm
            // '/' + 'root symbol' + 'month code' + 'year code'
            //"/ESZ24".to_string(),
            // FUTURE_OPTION #unsupported
            //"ESZ24.CME".to_string(),
            // INDEX
            "$SPX".to_string(),
            // MUTUAL_FUND
            "AAAIX".to_string(),
            // OPTION
            // Symbol (max. 6 characters) + Yr (YY) + Mo (MM) + Day (DD) + Call or Put (C/P) + Strike Price (#####.###) listed with five digits before the decimal and three digits following the decimal
            // "AAPL  240517C00100000".into(),
            get_option_chain("AAPL".to_string()).await,
        ];

        let api = client().await;
        for symbol in symbols {
            tracing::debug!(%symbol);
            let req = api.get_quote(symbol).await.unwrap();
            let rsp = req.send().await.unwrap();
            tracing::debug!(?rsp);
        }
    }

    #[cfg_attr(
        not(feature = "test_online"),
        ignore = r#"Without the "test_online" feature enabled, to activate it, corresponding SCHWAB_API_KEY, SCHWAB_SECRET and SCHWAB_CALLBACK_URL need to be provided in the environment."#
    )]
    #[test(tokio::test)]
    async fn test_get_option_chains() {
        let api = client().await;
        let mut req = api.get_option_chains("AAPL".into()).await.unwrap();
        req.days_to_expiration(3)
            .exp_month(parameter::Month::All)
            .contract_type(parameter::ContractType::All);
        let rsp = req.send().await.unwrap();
        tracing::debug!(?rsp);
    }

    async fn get_option_chain(symbol: String) -> String {
        let api = client().await;
        let req = api.get_option_chains(symbol).await.unwrap();
        let rsp = req.send().await.unwrap();
        if let Some(v) = rsp.call_exp_date_map.into_values().next()
            && let Some(mut v) = v.into_values().next()
        {
            return v.pop().expect("must exist").symbol;
        }

        unreachable!()
    }

    #[cfg_attr(
        not(feature = "test_online"),
        ignore = r#"Without the "test_online" feature enabled, to activate it, corresponding SCHWAB_API_KEY, SCHWAB_SECRET and SCHWAB_CALLBACK_URL need to be provided in the environment."#
    )]
    #[test(tokio::test)]
    async fn test_get_option_expiration_chain() {
        let api = client().await;
        let req = api
            .get_option_expiration_chain("AAPL".into())
            .await
            .unwrap();
        let rsp = req.send().await.unwrap();
        tracing::debug!(?rsp);
    }

    #[cfg_attr(
        not(feature = "test_online"),
        ignore = r#"Without the "test_online" feature enabled, to activate it, corresponding SCHWAB_API_KEY, SCHWAB_SECRET and SCHWAB_CALLBACK_URL need to be provided in the environment."#
    )]
    #[test(tokio::test)]
    async fn test_get_price_history() {
        let api = client().await;
        let req = api.get_price_history("AAPL".into()).await.unwrap();
        let rsp = req.send().await.unwrap();
        tracing::debug!(?rsp);
    }

    #[cfg_attr(
        not(feature = "test_online"),
        ignore = r#"Without the "test_online" feature enabled, to activate it, corresponding SCHWAB_API_KEY, SCHWAB_SECRET and SCHWAB_CALLBACK_URL need to be provided in the environment."#
    )]
    #[test(tokio::test)]
    async fn test_get_movers() {
        let api = client().await;
        let req = api.get_movers("$DJI".into()).await.unwrap();
        let rsp = req.send().await.unwrap();
        tracing::debug!(?rsp);
    }

    #[cfg_attr(
        not(feature = "test_online"),
        ignore = r#"Without the "test_online" feature enabled, to activate it, corresponding SCHWAB_API_KEY, SCHWAB_SECRET and SCHWAB_CALLBACK_URL need to be provided in the environment."#
    )]
    #[test(tokio::test)]
    async fn test_get_markets() {
        let api = client().await;
        let req = api
            .get_markets(vec![Market::Equity, Market::Option])
            .await
            .unwrap();
        let rsp = req.send().await.unwrap();
        tracing::debug!(?rsp);
    }

    #[cfg_attr(
        not(feature = "test_online"),
        ignore = r#"Without the "test_online" feature enabled, to activate it, corresponding SCHWAB_API_KEY, SCHWAB_SECRET and SCHWAB_CALLBACK_URL need to be provided in the environment."#
    )]
    #[test(tokio::test)]
    async fn test_get_market() {
        let api = client().await;
        let req = api.get_market(Market::Equity).await.unwrap();
        let rsp = req.send().await.unwrap();
        tracing::debug!(?rsp);
    }

    #[cfg_attr(
        not(feature = "test_online"),
        ignore = r#"Without the "test_online" feature enabled, to activate it, corresponding SCHWAB_API_KEY, SCHWAB_SECRET and SCHWAB_CALLBACK_URL need to be provided in the environment."#
    )]
    #[test(tokio::test)]
    async fn test_get_instruments() {
        let api = client().await;
        let req = api
            .get_instruments("VTI".into(), Projection::SymbolSearch)
            .await
            .unwrap();
        let rsp = req.send().await.unwrap();
        tracing::debug!(?rsp);

        let req = api
            .get_instruments("AAPL".into(), Projection::Fundamental)
            .await
            .unwrap();
        let rsp = req.send().await.unwrap();
        tracing::debug!(?rsp);

        let req = api
            .get_instruments("SNOW".into(), Projection::Fundamental)
            .await
            .unwrap();
        let rsp = req.send().await.unwrap();
        tracing::debug!(?rsp);
    }

    #[cfg_attr(
        not(feature = "test_online"),
        ignore = r#"Without the "test_online" feature enabled, to activate it, corresponding SCHWAB_API_KEY, SCHWAB_SECRET and SCHWAB_CALLBACK_URL need to be provided in the environment."#
    )]
    #[test(tokio::test)]
    async fn test_get_instrument() {
        let api = client().await;
        let req = api.get_instrument("922908769".into()).await.unwrap();
        let rsp = req.send().await.unwrap();
        tracing::debug!(?rsp);
    }

    #[cfg_attr(
        not(feature = "test_online"),
        ignore = r#"Without the "test_online" feature enabled, to activate it, corresponding SCHWAB_API_KEY, SCHWAB_SECRET and SCHWAB_CALLBACK_URL need to be provided in the environment."#
    )]
    #[test(tokio::test)]
    async fn test_get_instrument_unknown_cusip_is_an_error() {
        let api = client().await;
        let req = api.get_instrument("000000000".into()).await.unwrap();

        let err = req.send().await.unwrap_err();

        tracing::info!(%err, ?err, "unknown CUSIP");
        // No result: `Quote` with the CUSIP as invalid; or an error document from Schwab.
        assert!(
            matches!(err, Error::Quote(_) | Error::Response(_)),
            "{err:?}"
        );
    }

    #[cfg_attr(
        not(feature = "test_online"),
        ignore = r#"Without the "test_online" feature enabled, to activate it, corresponding SCHWAB_API_KEY, SCHWAB_SECRET and SCHWAB_CALLBACK_URL need to be provided in the environment."#
    )]
    #[test(tokio::test)]
    async fn test_get_account_order_unknown_order_is_a_service_error() {
        let api = client().await;
        let req = api
            .get_account_order(account_number().await, 1)
            .await
            .unwrap();

        let err = req.send().await.unwrap_err();

        tracing::info!(%err, ?err, "unknown order");
        assert!(matches!(err, Error::Service(_)), "{err:?}");
    }

    #[cfg_attr(
        not(feature = "test_online"),
        ignore = r#"Without the "test_online" feature enabled, to activate it, corresponding SCHWAB_API_KEY, SCHWAB_SECRET and SCHWAB_CALLBACK_URL need to be provided in the environment."#
    )]
    #[test(tokio::test)]
    async fn test_get_instruments_without_a_match_is_empty() {
        let api = client().await;
        let req = api
            .get_instruments("???".into(), Projection::SymbolSearch)
            .await
            .unwrap();

        // Schwab answers `{}` when nothing matches.
        let rsp = req.send().await.unwrap();

        assert!(rsp.instruments.is_empty(), "{rsp:?}");
    }

    #[cfg_attr(
        not(feature = "test_online"),
        ignore = r#"Without the "test_online" feature enabled, to activate it, corresponding SCHWAB_API_KEY, SCHWAB_SECRET and SCHWAB_CALLBACK_URL need to be provided in the environment."#
    )]
    #[test(tokio::test)]
    async fn test_get_account_numbers() {
        let api = client().await;
        let req = api.get_account_numbers().await.unwrap();
        let rsp = req.send().await.unwrap();
        tracing::debug!(?rsp);
    }

    async fn account_number() -> String {
        let api = client().await;
        let req = api.get_account_numbers().await.unwrap();
        let rsp = req.send().await.unwrap();
        rsp[0].hash_value.clone()
    }

    #[cfg_attr(
        not(feature = "test_online"),
        ignore = r#"Without the "test_online" feature enabled, to activate it, corresponding SCHWAB_API_KEY, SCHWAB_SECRET and SCHWAB_CALLBACK_URL need to be provided in the environment."#
    )]
    #[test(tokio::test)]
    async fn test_get_accounts() {
        let api = client().await;
        let req = api.get_accounts().await.unwrap();
        let rsp = req.send().await.unwrap();
        tracing::debug!(?rsp);
    }

    #[cfg_attr(
        not(feature = "test_online"),
        ignore = r#"Without the "test_online" feature enabled, to activate it, corresponding SCHWAB_API_KEY, SCHWAB_SECRET and SCHWAB_CALLBACK_URL need to be provided in the environment."#
    )]
    #[test(tokio::test)]
    async fn test_get_account() {
        let api = client().await;
        let req = api.get_account(account_number().await).await.unwrap();
        let rsp = req.send().await.unwrap();
        tracing::debug!(?rsp);
    }

    #[cfg_attr(
        not(feature = "test_online"),
        ignore = r#"Without the "test_online" feature enabled, to activate it, corresponding SCHWAB_API_KEY, SCHWAB_SECRET and SCHWAB_CALLBACK_URL need to be provided in the environment."#
    )]
    #[test(tokio::test)]
    async fn test_get_account_orders() {
        let api = client().await;
        let req = api
            .get_account_orders(
                account_number().await,
                chrono::NaiveDate::from_ymd_opt(2024, 1, 1)
                    .unwrap()
                    .and_hms_milli_opt(0, 0, 1, 444)
                    .unwrap()
                    .and_local_timezone(chrono::Utc)
                    .unwrap(),
                chrono::NaiveDate::from_ymd_opt(2025, 1, 1)
                    .unwrap()
                    .and_hms_milli_opt(0, 0, 1, 444)
                    .unwrap()
                    .and_local_timezone(chrono::Utc)
                    .unwrap(),
            )
            .await
            .unwrap();
        let rsp = req.send().await.unwrap();
        tracing::debug!(?rsp);
    }

    /// The id of a recent order. Schwab only keeps orders for a limited time, so a fixed
    /// range in the past ends up empty; the orders placed by `test_post_put_delete_account_order`
    /// are enough.
    async fn get_account_orders() -> i64 {
        let api = client().await;
        let now = chrono::Utc::now();
        let req = api
            .get_account_orders(
                account_number().await,
                now - chrono::Duration::days(30),
                now,
            )
            .await
            .unwrap();
        let rsp = req.send().await.unwrap();
        rsp.first()
            .expect("no order in the last 30 days: run test_post_put_delete_account_order first")
            .order_id
    }

    #[cfg_attr(
        not(all(feature = "test_online", feature = "danger")),
        ignore = r#"Without the "test_online" feature enabled, to activate it, corresponding SCHWAB_API_KEY, SCHWAB_SECRET and SCHWAB_CALLBACK_URL need to be provided in the environment."#
    )]
    #[allow(clippy::too_many_lines)]
    #[test(tokio::test)]
    async fn test_post_put_delete_account_order() {
        let api = client().await;

        let symbol = InstrumentRequest::Equity {
            symbol: "VEA".to_string(),
        };
        let quantity = to_number(1.0);
        let price = to_number(8.0);
        let modified_price = to_number(9.0);

        // preview
        let order_preview =
            model::OrderRequest::limit(symbol.clone(), Instruction::Buy, quantity, price).unwrap();
        let req = api
            .post_accounts_preview_order(account_number().await, order_preview)
            .await
            .unwrap();
        let preview = req.send().await.unwrap();
        tracing::debug!(?preview);

        // post
        let order_post =
            model::OrderRequest::limit(symbol.clone(), Instruction::Buy, quantity, price).unwrap();
        let req = api
            .post_account_order(account_number().await, order_post.clone())
            .await
            .unwrap();
        let order_id = req.send().await.unwrap().unwrap();

        // post check
        let req = api
            .get_account_order(account_number().await, order_id)
            .await
            .unwrap();
        let order_post_check = req.send().await.unwrap();
        tracing::debug!(?order_post_check);
        assert_eq!(
            order_post_check.session,
            model::trader::order::Session::Normal
        );
        assert_number_eq!(order_post_check.price, price);
        assert_eq!(
            order_post_check.duration,
            model::trader::order::Duration::Day
        );
        assert_eq!(
            order_post_check.order_type,
            model::trader::order::OrderType::Limit
        );
        assert_eq!(
            InstrumentRequest::try_from(
                order_post_check.order_leg_collection[0].instrument.clone()
            )
            .unwrap(),
            symbol
        );
        assert_eq!(
            Into::<Instruction>::into(order_post_check.order_leg_collection[0].instruction),
            Instruction::Buy
        );
        assert_number_eq!(order_post_check.order_leg_collection[0].quantity, quantity);

        // put
        let order_id = order_post_check.order_id;
        let mut order_put: model::OrderRequest = order_post_check.try_into().unwrap();
        order_put.price = Some(modified_price);
        let req = api
            .put_account_order(account_number().await, order_id, order_put.clone())
            .await
            .unwrap();
        let order_id = req.send().await.unwrap().unwrap();

        // put check
        let req = api
            .get_account_order(account_number().await, order_id)
            .await
            .unwrap();
        let order_put_check = req.send().await.unwrap();
        tracing::debug!(?order_put_check);
        assert_eq!(
            order_put_check.session,
            model::trader::order::Session::Normal
        );
        assert_number_eq!(order_put_check.price, modified_price);
        assert_eq!(
            order_put_check.duration,
            model::trader::order::Duration::Day
        );
        assert_eq!(
            order_put_check.order_type,
            model::trader::order::OrderType::Limit
        );
        assert_eq!(
            InstrumentRequest::try_from(order_put_check.order_leg_collection[0].instrument.clone())
                .unwrap(),
            symbol
        );
        assert_eq!(
            Into::<Instruction>::into(order_put_check.order_leg_collection[0].instruction),
            Instruction::Buy
        );
        assert_number_eq!(order_put_check.order_leg_collection[0].quantity, quantity);

        // delete
        let req = api
            .delete_account_order(account_number().await, order_id)
            .await
            .unwrap();
        req.send().await.unwrap();

        // get check
        let req = api
            .get_account_order(account_number().await, order_id)
            .await
            .unwrap();
        let order = req.send().await.unwrap();
        tracing::debug!(?order);
        assert_eq!(
            order.order_activity_collection.unwrap()[0].execution_type,
            ExecutionType::Canceled
        );
    }

    #[cfg_attr(
        not(feature = "test_online"),
        ignore = r#"Without the "test_online" feature enabled, to activate it, corresponding SCHWAB_API_KEY, SCHWAB_SECRET and SCHWAB_CALLBACK_URL need to be provided in the environment."#
    )]
    #[test(tokio::test)]
    async fn test_get_account_order() {
        let api = client().await;
        let req = api
            .get_account_order(account_number().await, get_account_orders().await)
            .await
            .unwrap();
        let rsp = req.send().await.unwrap();
        tracing::debug!(?rsp);
    }

    #[cfg_attr(
        not(feature = "test_online"),
        ignore = r#"Without the "test_online" feature enabled, to activate it, corresponding SCHWAB_API_KEY, SCHWAB_SECRET and SCHWAB_CALLBACK_URL need to be provided in the environment."#
    )]
    #[test(tokio::test)]
    async fn test_get_accounts_orders() {
        let api = client().await;
        let req = api
            .get_accounts_orders(
                chrono::NaiveDate::from_ymd_opt(2024, 6, 1)
                    .unwrap()
                    .and_hms_milli_opt(0, 0, 1, 444)
                    .unwrap()
                    .and_local_timezone(chrono::Utc)
                    .unwrap(),
                chrono::NaiveDate::from_ymd_opt(2025, 5, 20)
                    .unwrap()
                    .and_hms_milli_opt(0, 0, 1, 444)
                    .unwrap()
                    .and_local_timezone(chrono::Utc)
                    .unwrap(),
            )
            .await
            .unwrap();
        let rsp = req.send().await.unwrap();
        tracing::debug!(?rsp);
    }

    #[cfg_attr(
        not(all(feature = "test_online")),
        ignore = r#"Without the "test_online" feature enabled, to activate it, corresponding SCHWAB_API_KEY, SCHWAB_SECRET and SCHWAB_CALLBACK_URL need to be provided in the environment."#
    )]
    #[test(tokio::test)]
    async fn test_post_accounts_preview_order() {
        let api = client().await;
        let req = api
            .post_accounts_preview_order(
                account_number().await,
                model::OrderRequest::limit(
                    InstrumentRequest::Equity {
                        symbol: "VEA".to_string(),
                    },
                    Instruction::Buy,
                    to_number(1.0),
                    to_number(10.0),
                )
                .unwrap(),
            )
            .await
            .unwrap();
        let rsp = req.send().await.unwrap();
        tracing::debug!(?rsp);
    }

    /// `Tokener::revoke` against the real Schwab (DESTRUCTIVE).
    ///
    /// It revokes the refresh token stored in `~/.credentials/Schwab-rust.json`, so afterwards
    /// that token is useless and the next run has to log in again. It only runs when
    /// `SCHWAB_REVOKE_TEST=1` is set:
    ///
    /// ```text
    /// SCHWAB_REVOKE_TEST=1 cargo test --features test_online \
    ///     test_revoke_refresh_token -- --ignored --nocapture
    /// ```
    #[ignore = "Destructive: revokes the stored refresh token. See the doc comment."]
    #[test(tokio::test)]
    async fn test_revoke_refresh_token() {
        if std::env::var("SCHWAB_REVOKE_TEST").as_deref() != Ok("1") {
            tracing::warn!("SCHWAB_REVOKE_TEST=1 is not set; nothing was revoked");
            return;
        }

        #[allow(clippy::option_env_unwrap)]
        let key = option_env!("SCHWAB_API_KEY").expect("SCHWAB_API_KEY");
        #[allow(clippy::option_env_unwrap)]
        let secret = option_env!("SCHWAB_SECRET").expect("SCHWAB_SECRET");
        let api = client().await;
        let path = dirs::home_dir()
            .expect("home dir")
            .join(".credentials")
            .join("Schwab-rust.json");
        let stored: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).expect("a stored token")).unwrap();
        let refresh = stored["refresh"]
            .as_str()
            .expect("a refresh token")
            .to_string();

        api.tokener.revoke().await.unwrap();

        assert!(!path.exists(), "the token file must be deleted");

        // Schwab itself no longer accepts the old refresh token.
        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs([("grant_type", "refresh_token"), ("refresh_token", &refresh)])
            .finish();
        let rsp = Client::new()
            .post("https://api.schwabapi.com/v1/oauth/token")
            .basic_auth(key, Some(secret))
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(body)
            .send()
            .await
            .unwrap();
        let status = rsp.status();
        // Never show a success body: it holds tokens.
        assert!(
            !status.is_success(),
            "the revoked refresh token still refreshes"
        );
        tracing::info!(%status, body = %rsp.text().await.unwrap().chars().take(300).collect::<String>(), "refresh after revoking");
    }

    /// Several `types` are sent comma-separated; Schwab accepts them and returns only those.
    #[cfg_attr(
        not(feature = "test_online"),
        ignore = r#"Without the "test_online" feature enabled, to activate it, corresponding SCHWAB_API_KEY, SCHWAB_SECRET and SCHWAB_CALLBACK_URL need to be provided in the environment."#
    )]
    #[test(tokio::test)]
    async fn test_get_account_transactions_with_several_types() {
        let api = client().await;
        let account_number = account_number().await;
        let start = chrono::NaiveDate::from_ymd_opt(2023, 5, 1)
            .unwrap()
            .and_hms_milli_opt(0, 0, 1, 444)
            .unwrap()
            .and_utc();
        let end = chrono::NaiveDate::from_ymd_opt(2024, 5, 1)
            .unwrap()
            .and_hms_milli_opt(0, 0, 1, 444)
            .unwrap()
            .and_utc();

        let one = api
            .get_account_transactions(
                account_number.clone(),
                start,
                end,
                vec![TransactionType::Trade],
            )
            .await
            .unwrap()
            .send()
            .await
            .unwrap();
        let two = api
            .get_account_transactions(
                account_number,
                start,
                end,
                vec![TransactionType::Trade, TransactionType::DividendOrInterest],
            )
            .await
            .unwrap()
            .send()
            .await
            .unwrap();

        assert!(
            two.len() >= one.len(),
            "several types returned fewer items than one: {} < {}",
            two.len(),
            one.len()
        );
        assert!(two.iter().all(|t| matches!(
            t.type_field,
            model::trader::transactions::TransactionType::Trade
                | model::trader::transactions::TransactionType::DividendOrInterest
        )));
    }

    #[cfg_attr(
        not(feature = "test_online"),
        ignore = r#"Without the "test_online" feature enabled, to activate it, corresponding SCHWAB_API_KEY, SCHWAB_SECRET and SCHWAB_CALLBACK_URL need to be provided in the environment."#
    )]
    #[test(tokio::test)]
    async fn test_get_account_transactions() {
        // # duplicate field `assetType`
        let api = client().await;
        let req = api
            .get_account_transactions(
                account_number().await,
                chrono::NaiveDate::from_ymd_opt(2023, 5, 1)
                    .unwrap()
                    .and_hms_milli_opt(0, 0, 1, 444)
                    .unwrap()
                    .and_local_timezone(chrono::Utc)
                    .unwrap(),
                chrono::NaiveDate::from_ymd_opt(2024, 5, 1)
                    .unwrap()
                    .and_hms_milli_opt(0, 0, 1, 444)
                    .unwrap()
                    .and_local_timezone(chrono::Utc)
                    .unwrap(),
                vec![TransactionType::Trade],
            )
            .await
            .unwrap();
        let rsp = req.send().await.unwrap();
        tracing::debug!(?rsp);
    }

    async fn get_account_transactions() -> i64 {
        // # duplicate field `assetType`

        let api = client().await;
        let req = api
            .get_account_transactions(
                account_number().await,
                chrono::NaiveDate::from_ymd_opt(2023, 5, 1)
                    .unwrap()
                    .and_hms_milli_opt(0, 0, 1, 444)
                    .unwrap()
                    .and_local_timezone(chrono::Utc)
                    .unwrap(),
                chrono::NaiveDate::from_ymd_opt(2024, 5, 1)
                    .unwrap()
                    .and_hms_milli_opt(0, 0, 1, 444)
                    .unwrap()
                    .and_local_timezone(chrono::Utc)
                    .unwrap(),
                vec![TransactionType::Trade],
            )
            .await
            .unwrap();
        let rsp = req.send().await.unwrap();
        rsp[0].activity_id
    }

    #[cfg_attr(
        not(feature = "test_online"),
        ignore = r#"Without the "test_online" feature enabled, to activate it, corresponding SCHWAB_API_KEY, SCHWAB_SECRET and SCHWAB_CALLBACK_URL need to be provided in the environment."#
    )]
    #[test(tokio::test)]
    async fn test_get_account_transaction() {
        // # duplicate field `assetType`

        let api = client().await;
        let req = api
            .get_account_transaction(account_number().await, get_account_transactions().await)
            .await
            .unwrap();
        let rsp = req.send().await.unwrap();
        tracing::debug!(?rsp);
    }

    #[cfg_attr(
        not(feature = "test_online"),
        ignore = r#"Without the "test_online" feature enabled, to activate it, corresponding SCHWAB_API_KEY, SCHWAB_SECRET and SCHWAB_CALLBACK_URL need to be provided in the environment."#
    )]
    #[test(tokio::test)]
    async fn test_get_user_preference() {
        let api = client().await;
        let req = api.get_user_preference().await.unwrap();
        let rsp = req.send().await.unwrap();
        tracing::debug!(?rsp);
    }

    #[test(tokio::test)]
    async fn test_save_raw_json_creates_formatted_file() {
        let dir = tempdir().expect("Failed to create temp dir");
        let temp_path = dir.path();

        let model_name = "test_model";
        let raw_json = r#"{"id":1,"name":"test","status":"active"}"#;
        let expected_substring = "\"name\": \"test\"";

        save_raw_json(temp_path.to_str().unwrap(), model_name, raw_json);

        let entries = fs::read_dir(temp_path).expect("Should be able to read temp directory");
        let found = entries.flatten().any(|entry| {
            let file_name = entry.file_name().to_string_lossy().into_owned();
            if file_name.contains(model_name)
                && Path::new(&file_name)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
            {
                let content = fs::read_to_string(entry.path()).expect("Should read file content");

                assert!(
                    content.contains(expected_substring),
                    "JSON should be pretty-printed"
                );
                assert!(
                    content.contains('\n'),
                    "Pretty-printed JSON should contain newlines"
                );
                return true;
            }
            false
        });

        assert!(found, "JSON file should exist in the temp directory");
    }

    #[test(tokio::test)]
    async fn test_save_raw_json_handles_invalid_json() {
        let dir = tempdir().expect("Failed to create temp dir");
        let temp_path = dir.path();

        let model_name = "invalid_test";
        let invalid_json = "{ not a json }";

        save_raw_json(temp_path.to_str().unwrap(), model_name, invalid_json);

        let entries = fs::read_dir(temp_path).expect("Should read temp directory");
        let found = entries.flatten().any(|entry| {
            let file_name = entry.file_name().to_string_lossy().into_owned();
            if file_name.contains(model_name) {
                let content = fs::read_to_string(entry.path()).unwrap();
                return content == invalid_json;
            }
            false
        });

        assert!(found, "Invalid JSON should still be saved as raw text");
    }

    #[cfg(unix)]
    #[test]
    fn test_save_raw_json_is_private_to_the_user() {
        let dir = tempdir().unwrap();
        save_raw_json(dir.path().to_str().unwrap(), "private", r#"{"a":1}"#);

        let entry = fs::read_dir(dir.path()).unwrap().next().unwrap().unwrap();
        let mode = entry.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    async fn fetch_from(server: &mockito::ServerGuard) -> Result<model::AccountNumbers, Error> {
        fetch::<_, model::ServiceError>(
            Client::new().get(format!("{}/x", server.url())),
            "AccountNumbers",
        )
        .await
    }

    #[test(tokio::test)]
    async fn test_a_failure_status_without_an_error_document_is_kept() {
        let mut server = mockito::Server::new_async().await;
        // An empty body: nothing to decode and nothing worth saving.
        let _m = server
            .mock("GET", "/x")
            .with_status(502)
            .create_async()
            .await;

        let err = fetch_from(&server).await.unwrap_err();

        assert!(
            matches!(&err, Error::HttpStatus { status, .. } if status.as_u16() == 502),
            "{err}"
        );
    }

    #[test(tokio::test)]
    async fn test_a_failure_status_with_an_error_document_is_decoded() {
        let mut server = mockito::Server::new_async().await;
        let _m = server
            .mock("GET", "/x")
            .with_status(401)
            .with_body(r#"{"message":"Unauthorized"}"#)
            .create_async()
            .await;

        let err = fetch_from(&server).await.unwrap_err();

        assert!(
            matches!(&err, Error::Service(e) if e.message.as_deref() == Some("Unauthorized")),
            "{err}"
        );
    }

    #[test]
    fn test_instruments_without_a_match_decode_as_empty() {
        let rsp: model::Instruments = serde_json::from_str("{}").unwrap();

        assert!(rsp.instruments.is_empty());
    }
}
