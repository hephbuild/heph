mod addr;
pub use addr::{Addr, AddrInner};

mod plugin_file;
pub use plugin_file::{
    PLUGIN_FILE_ARG, PLUGIN_FILE_TARGET, PLUGIN_PKG_PREFIX, plugin_file_addr, plugin_of_package,
};

mod param;
pub use param::{
    InvalidParamName, InvalidParamValue, MAX_PARAM_NAME_LEN, MAX_PARAM_VALUE_LEN, MAX_PARAMS,
    ParamName, ParamValue, ParamValueRule,
};

mod parse;
pub use parse::AddrParseError;
pub use parse::check_arg_key;
pub use parse::check_name;
pub use parse::parse_addr;
pub use parse::parse_addr_with_base;
pub use parse::quoted_span_end;
