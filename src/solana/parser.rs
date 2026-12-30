use super::structs::{
    AccountAddress, CustomIdlConfig, IdlParseError, IdlRecord, SolTransfer, SolanaAccount,
    SolanaAddressTableLookup, SolanaInstruction, SolanaMetadata, SolanaParseResponse,
    SolanaParsedInstructionData, SolanaParsedTransaction, SolanaParsedTransactionPayload,
    SolanaSingleAddressTableLookup, SolanaTransactionConfig, SplTransfer,
};
use crate::solana::idl_parser;
use hex;
use solana_hash::Hash;
use solana_message::{
    compiled_instruction::CompiledInstruction,
    v0::{Message as VersionZeroMessage, MessageAddressTableLookup},
    v1, Message as LegacyMessage, MessageHeader, VersionedMessage,
};
use solana_pubkey::Pubkey;
use solana_system_interface::instruction::SystemInstruction;
use std::{
    collections::{HashMap, HashSet},
    error::Error,
};

// Length of a solana signature in bytes (64 bytes long)
pub const LEN_SOL_SIGNATURE_BYTES: usize = 64;
// Length of a solana account key in bytes (32 bytes long)
pub const LEN_SOL_ACCOUNT_KEY_BYTES: usize = 32;
// This is the length of the header of a compact array -- a pattern used multiple times in solana transactions (length of header is 1 byte)
pub const LEN_ARRAY_HEADER_BYTES: usize = 1;
// Length of a solana message header in bytes (3 bytes long)
pub const LEN_MESSAGE_HEADER_BYTES: usize = 3;
// This is a string representation of the account address of the Solana System Program -- the main native program that "owns" user accounts and is in charge of facilitating basic SOL transfers among other things
pub const SOL_SYSTEM_PROGRAM_KEY: &str = "11111111111111111111111111111111";
// This is a string representation of the account address of the Token Program -- Used for transferring SPL tokens
pub const TOKEN_PROGRAM_KEY: &str = "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA";
// This is a string representation of the account address for the Token 2022 Program which is a strict superset of the old Token Program, used to add extra functionality -- Used for transferring SPL tokens
pub const TOKEN_2022_PROGRAM_KEY: &str = "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb";
// Versioned transactions have a prefix of 0x80
const V0_TRANSACTION_INDICATOR: u8 = 0x80;
// v1 transactions have a prefix of `0x81`, included in the signed message
const V1_TRANSACTION_INDICATOR: u8 = 0x81;
// Max size in bytes of a serialized v1 transaction, including its signatures
const V1_MAX_TRANSACTION_SIZE: usize = 4096;
// Length of the fixed-size start of a v1 message: version (1), header (3), config mask (4), lifetime specifier (32), instruction count (1) and account count (1)
const LEN_V1_FIXED_HEADER_BYTES: usize = 42;
// A first byte with the top bit set marks a versioned message (version in the low 7 bits); a legacy message starts with its signer count, which is below 128
const VERSIONED_MESSAGE_PREFIX: u8 = 0x80;

/// Entrypoint to parsing (legacy API)
///
/// # Arguments
/// * `unsigned_tx` - Hex string of the transaction to parse
/// * `full_transaction` - Whether the input is a full transaction or just a message
/// * `custom_idls` - Optional map of program_id -> (idl_json, override_builtin)
///   - idl_json: JSON string of the IDL
///   - override_builtin: if true, use custom IDL even if a built-in exists for this program_id
///   - Pass `None` to use only built-in IDLs (default behavior)
pub fn parse_transaction(
    unsigned_tx: String,
    full_transaction: bool,
    custom_idls: Option<HashMap<String, (String, bool)>>,
) -> Result<SolanaParseResponse, Box<dyn Error>> {
    // Convert old API to new API
    let custom_configs = custom_idls.map(CustomIdlConfig::from_legacy_map);
    parse_transaction_with_idls(unsigned_tx, full_transaction, custom_configs)
}

/// Parse a Solana transaction with custom IDLs
///
/// This is the preferred API for passing custom IDLs. It supports both pre-parsed
/// `Idl` structs and JSON strings via `CustomIdlConfig`.
///
/// # Arguments
/// * `unsigned_tx` - Hex string of the transaction to parse
/// * `full_transaction` - Whether the input is a full transaction or just a message
/// * `custom_idls` - Optional map of program_id -> CustomIdlConfig
///   - Use `CustomIdlConfig::from_idl(idl, override)` to pass a pre-parsed Idl struct
///   - Use `CustomIdlConfig::from_json(json, override)` to pass a JSON string
///   - Pass `None` to use only built-in IDLs (default behavior)
///
/// # Example
/// ```ignore
/// use solana_parser::{parse_transaction_with_idls, CustomIdlConfig, Idl};
/// use std::collections::HashMap;
///
/// // Using a pre-parsed IDL
/// let idl: Idl = /* ... */;
/// let mut custom_idls = HashMap::new();
/// custom_idls.insert(
///     "program_id".to_string(),
///     CustomIdlConfig::from_idl(idl, true), // override built-in
/// );
///
/// let result = parse_transaction_with_idls(tx_hex, true, Some(custom_idls));
/// ```
pub fn parse_transaction_with_idls(
    unsigned_tx: String,
    full_transaction: bool,
    custom_idls: Option<HashMap<String, CustomIdlConfig>>,
) -> Result<SolanaParseResponse, Box<dyn Error>> {
    if unsigned_tx.is_empty() {
        return Err("Transaction is empty".into());
    }

    let tx = SolanaTransaction::new_with_idls(&unsigned_tx, full_transaction, custom_idls)
        .map_err(|e| {
            Box::<dyn std::error::Error>::from(format!("Unable to parse transaction: {e}"))
        })?;

    // use the sanitize message to check for malformed transactions
    tx.message.sanitize().map_err(|e| {
        Box::<dyn std::error::Error>::from(format!(
            "Solana transaction message failed sanitization check: {e}"
        ))
    })?;

    let payload = SolanaParsedTransactionPayload {
        transaction_metadata: Some(tx.transaction_metadata()?),
        unsigned_payload: unsigned_tx,
    };

    Ok(SolanaParseResponse {
        solana_parsed_transaction: SolanaParsedTransaction {
            payload: Some(payload),
        },
    })
}

/*
Parse Solana Transaction
- This function takes an unsigned solana transaction hex string and parses it as a v1, v0 or legacy transaction (v0 transactions include Address Lookup Tables which allow more addresses to be included in a transaction by only including references to the addresses instead of the whole string)
*/
#[allow(dead_code)] // Kept for backwards compatibility, use parse_solana_transaction_with_idls
fn parse_solana_transaction(
    unsigned_tx: &str,
    full_transaction: bool,
    custom_idls: Option<HashMap<String, (String, bool)>>,
) -> Result<SolanaTransaction, Box<dyn std::error::Error>> {
    // Convert old API to new API
    let custom_configs = custom_idls.map(CustomIdlConfig::from_legacy_map);
    parse_solana_transaction_with_idls(unsigned_tx, full_transaction, custom_configs)
}

fn parse_solana_transaction_with_idls(
    unsigned_tx: &str,
    full_transaction: bool,
    custom_idls: Option<HashMap<String, CustomIdlConfig>>,
) -> Result<SolanaTransaction, Box<dyn std::error::Error>> {
    let unsigned_tx_bytes: Vec<u8> = hex::decode(unsigned_tx)
        .map_err(|_| "unsigned Solana transaction provided is invalid hex")?;

    if unsigned_tx_bytes.is_empty() {
        return Err(Box::<dyn std::error::Error>::from(
            "unsigned Solana transaction provided must be non-empty",
        ));
    }

    let custom_idl_records = idl_parser::construct_idl_records_map(custom_idls)?;

    // Check for v1 first: its signatures come last, so there is no leading signature count.
    // `0x81` can't be a real signature count: 129 signatures exceed the 1232-byte limit.
    if unsigned_tx_bytes[0] == V1_TRANSACTION_INDICATOR {
        let (message, signatures) = parse_solana_v1_transaction(&unsigned_tx_bytes, full_transaction).map_err(|e| {
            if full_transaction {
                format!("Error parsing full transaction. If this is just a message instead of a full transaction, parse using the --message flag. Parsing Error: {e}")
            } else {
                format!("Error parsing message. If this is a full solana transaction with signatures or signature placeholders, parse using the --transaction flag. Parsing Error: {e}")
            }
        })?;
        return Ok(SolanaTransaction {
            message,
            signatures,
            custom_idl_records,
        });
    }

    if full_transaction {
        let (signatures, tx_body) = parse_signatures(&unsigned_tx_bytes)?;
        validate_length(tx_body, LEN_MESSAGE_HEADER_BYTES, "Message Header")?;
        reject_unsupported_version(tx_body[0])?;
        let message = match tx_body[0] {
            V0_TRANSACTION_INDICATOR => parse_solana_v0_transaction(&tx_body[LEN_ARRAY_HEADER_BYTES..tx_body.len()]).map_err(|e| format!("Error parsing full transaction. If this is just a message instead of a full transaction, parse using the --message flag. Parsing Error: {e:#?}"))?,
            _ => parse_solana_legacy_transaction(tx_body).map_err(|e| format!("Error parsing full transaction. If this is just a message instead of a full transaction, parse using the --message flag. Parsing Error: {e:#?}"))?,
        };
        return Ok(SolanaTransaction {
            message,
            signatures,
            custom_idl_records,
        });
    }
    reject_unsupported_version(unsigned_tx_bytes[0])?;
    let message = match unsigned_tx_bytes[0] {
        V0_TRANSACTION_INDICATOR => parse_solana_v0_transaction(&unsigned_tx_bytes[LEN_ARRAY_HEADER_BYTES..unsigned_tx_bytes.len()]).map_err(|e| format!("Error parsing message. If this is a serialized Solana transaction with signatures, parse using the --transaction flag. Parsing error: {e:#?}"))?,
        _ => parse_solana_legacy_transaction(&unsigned_tx_bytes).map_err(|e| format!("Error parsing message. If this is a full solana transaction with signatures or signature placeholders, parse using the --transaction flag. Parsing Error: {e:#?}"))?,
    };
    Ok(SolanaTransaction {
        message,
        signatures: vec![],
        custom_idl_records,
    }) // Signatures array is empty when we are parsing a message (using --message) as opposed to a full transaction
}

/*
Reject Unsupported Version
- v1 is handled before this check, so only legacy and v0 messages are valid here. Any other versioned prefix would otherwise fall through to the legacy parser and be read with the wrong layout
*/
fn reject_unsupported_version(first_byte: u8) -> Result<(), Box<dyn Error>> {
    if first_byte & VERSIONED_MESSAGE_PREFIX != 0 && first_byte != V0_TRANSACTION_INDICATOR {
        return Err(format!(
            "unsupported Solana message version {}",
            first_byte & !VERSIONED_MESSAGE_PREFIX
        )
        .into());
    }
    Ok(())
}

/*
Parse Solana Legacy Transaction
- This function sequentially parses each separate section of a solana legacy transaction and constructs a Legacy message object as defined by the Solana SDK
*/
fn parse_solana_legacy_transaction(tx_body: &[u8]) -> Result<VersionedMessage, Box<dyn Error>> {
    let (header, tx_body_remainder) = parse_header(tx_body)?;
    let (account_keys, tx_body_remainder) = parse_accounts(tx_body_remainder)?;
    let (recent_blockhash, tx_body_remainder) = parse_block_hash(tx_body_remainder)?;
    let (instructions, tx_body_remainder) = parse_instructions(tx_body_remainder)?;
    if !tx_body_remainder.is_empty() {
        return Err(
            "Legacy Transaction formatted incorrectly contains extraneous bytes at the end".into(),
        );
    }
    let message = VersionedMessage::Legacy(LegacyMessage {
        header,
        account_keys,
        recent_blockhash,
        instructions,
    });
    Ok(message)
}

/*
Parse Solana V0 Transaction
- This function sequentially parses each separate section of a solana v0 transaction and constructs a v0 message object as defined by the Solana SDK
*/
fn parse_solana_v0_transaction(tx_body: &[u8]) -> Result<VersionedMessage, Box<dyn Error>> {
    let (header, tx_body_remainder) = parse_header(tx_body)?;
    let (account_keys, tx_body_remainder) = parse_accounts(tx_body_remainder)?;
    let (recent_blockhash, tx_body_remainder) = parse_block_hash(tx_body_remainder)?;
    let (instructions, tx_body_remainder) = parse_instructions(tx_body_remainder)?;
    let (address_table_lookups, tx_body_remainder) =
        parse_address_table_lookups(tx_body_remainder)?;
    if !tx_body_remainder.is_empty() {
        return Err(
            "Solana V0 Transaction formatted incorrectly contains extraneous bytes at the end"
                .into(),
        );
    }

    let message = VersionedMessage::V0(VersionZeroMessage {
        header,
        account_keys,
        recent_blockhash,
        instructions,
        address_table_lookups,
    });
    Ok(message)
}

/*
Parse Solana V1 Transaction
- This function parses a v1 message, plus its trailing signatures if `full_transaction` is set
*/
fn parse_solana_v1_transaction(
    bytes: &[u8],
    full_transaction: bool,
) -> Result<(VersionedMessage, Vec<Signature>), Box<dyn Error>> {
    let (message_bytes, signature_bytes) = split_v1_transaction(bytes, full_transaction)?;
    let message = v1::deserialize(&message_bytes[LEN_ARRAY_HEADER_BYTES..])
        .map_err(|e| format!("invalid v1 message: {e}"))?;
    let message = VersionedMessage::V1(message);
    message
        .sanitize()
        .map_err(|e| format!("invalid v1 transaction: {e}"))?;
    if message.serialize() != message_bytes {
        return Err("noncanonical v1 message".into());
    }
    let signatures = signature_bytes
        .chunks_exact(LEN_SOL_SIGNATURE_BYTES)
        .map(<[u8]>::to_vec)
        .collect();
    Ok((message, signatures))
}

/*
Split V1 Transaction
- This function checks the v1 header limits and splits the input into message bytes and signature bytes
- The message length is derived from the header, so truncated input and extra bytes are both rejected
- The size limit covers the signatures, so it applies to a bare message as if its signatures were present
*/
#[allow(clippy::type_complexity)]
fn split_v1_transaction(
    bytes: &[u8],
    full_transaction: bool,
) -> Result<(&[u8], &[u8]), Box<dyn Error>> {
    validate_length(bytes, LEN_V1_FIXED_HEADER_BYTES, "V1 Message Header")?;
    let signers = usize::from(bytes[1]);
    let readonly_signers = usize::from(bytes[2]);
    let readonly_non_signers = usize::from(bytes[3]);
    let instructions = usize::from(bytes[40]);
    let accounts = usize::from(bytes[41]);
    if !(1..=12).contains(&signers)
        || accounts > 64
        || accounts < signers
        || instructions > 64
        || readonly_signers >= signers
        || readonly_non_signers > accounts - signers
    {
        return Err("invalid v1 transaction header".into());
    }

    // Bits 0 and 1 hold the two halves of the priority fee, so they must be set together
    let mask = u32::from_le_bytes(bytes[4..8].try_into()?);
    if mask & !0x1f != 0 || !matches!(mask & 3, 0 | 3) {
        return Err("invalid v1 transaction config mask".into());
    }

    let instruction_headers_start = LEN_V1_FIXED_HEADER_BYTES
        + accounts * LEN_SOL_ACCOUNT_KEY_BYTES
        + mask.count_ones() as usize * 4;
    let mut message_len = instruction_headers_start + instructions * 4;
    let instruction_headers = bytes
        .get(instruction_headers_start..message_len)
        .ok_or("truncated v1 instruction headers")?;
    for header in instruction_headers.chunks_exact(4) {
        message_len +=
            usize::from(header[1]) + usize::from(u16::from_le_bytes([header[2], header[3]]));
    }

    let signatures_len = signers * LEN_SOL_SIGNATURE_BYTES;
    if message_len + signatures_len > V1_MAX_TRANSACTION_SIZE {
        return Err(format!("v1 transaction exceeds {V1_MAX_TRANSACTION_SIZE} bytes").into());
    }
    let expected_len = if full_transaction {
        message_len + signatures_len
    } else {
        message_len
    };
    if bytes.len() != expected_len {
        return Err("invalid v1 message or signature length".into());
    }
    Ok(bytes.split_at(message_len))
}

/*
Validate Length
- Context: Solana transactions must be parsed sequentially because it's formatting includes "Compact Arrays" who specify their length by their first byte, so the length of each section is not known beforehand
- This function validates the remaining bytes of a solana transaction to see whether the remaining bytes are greater than or equal to the calculated length of the next section, and errors with the section name if not

- Args:
    - Bytes -- this is the remainder bytes that you are checking for length
    - Length -- this is the length that you are checking for
    - Section -- this is the section of the solana transaction that you are currently parsing, used to surface for errors
*/
fn validate_length(
    bytes: &[u8],
    length: usize,
    section: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    if bytes.len() < length {
        return Err(format!(
            "Unsigned transaction provided is incorrectly formatted, error while parsing {section}"
        )
        .into());
    }
    Ok(())
}

// Checks whether a compact-encoded array length exceeds the byte length of the
// remaining transaction. Every instruction consumes at least one byte, so this
// also prevents an inflated count from causing an excessive allocation.
fn verify_compact16_max_length<'a>(
    length: usize,
    bytes: &'a [u8],
    section: &str,
) -> Result<(usize, &'a [u8]), Box<dyn std::error::Error>> {
    let bytes_len = bytes.len();
    if bytes_len < length {
        return Err(format!(
            "error parsing unsigned transaction: indicated compact-encoded array length {length} exceeds transaction byte length {bytes_len} for {section}"
        )
        .into());
    }
    Ok((length, bytes))
}

// Reads a compact-u16 array length and bounds it by the remaining bytes. Every
// array length in a message (signatures, account keys, instructions, address
// table lookups) is a compact-u16, not a single byte.
fn read_compact_array_len<'a>(
    bytes: &'a [u8],
    section: &str,
) -> Result<(usize, &'a [u8]), Box<dyn std::error::Error>> {
    read_compact_u16(bytes).and_then(|(length, remaining_bytes)| {
        verify_compact16_max_length(length, remaining_bytes, section)
    })
}

/*
Parse Signatures
- Context: Solana transactions contain a compact array of signatures at the beginning of a transaction
- This function parses these signatures.
- NOTE: This is only relevant for when we are parsing FULL TRANSACTIONS (using the flag --transasction) not when we are parsing only the message (using --message)
*/
#[allow(clippy::type_complexity)]
fn parse_signatures(
    unsigned_tx_bytes: &[u8],
) -> Result<(Vec<Signature>, &[u8]), Box<dyn std::error::Error>> {
    let (num_signatures, remainder) = read_compact_array_len(unsigned_tx_bytes, "Signatures")?;
    let parse_len = num_signatures * LEN_SOL_SIGNATURE_BYTES;
    validate_length(remainder, parse_len, "Signatures")?;
    let signatures: Vec<Signature> = remainder
        .chunks_exact(LEN_SOL_SIGNATURE_BYTES)
        .take(num_signatures)
        .map(<[u8]>::to_vec)
        .collect();
    Ok((signatures, &remainder[parse_len..]))
}

/*
Parse Header
- This function is used to parse the three bytes at the beginning of a solana transaction message that comprise the header.
- The bytes specify the number of signatures required, the number of read only signing accounts, and the number of read only non signer accounts in the transaction
*/
fn parse_header(
    tx_body_remainder: &[u8],
) -> Result<(MessageHeader, &[u8]), Box<dyn std::error::Error>> {
    validate_length(
        tx_body_remainder,
        LEN_MESSAGE_HEADER_BYTES,
        "Message Header",
    )?;
    let message_header = MessageHeader {
        num_required_signatures: tx_body_remainder[0],
        num_readonly_signed_accounts: tx_body_remainder[1],
        num_readonly_unsigned_accounts: tx_body_remainder[2],
    };
    Ok((
        message_header,
        &tx_body_remainder[LEN_MESSAGE_HEADER_BYTES..tx_body_remainder.len()],
    ))
}

/*
Parse Accounts
- This function parses the compact array of all static account keys (as opposed to address table lookups) included in this transaction
*/
#[allow(clippy::type_complexity)]
fn parse_accounts(
    tx_body_remainder: &[u8],
) -> Result<(Vec<Pubkey>, &[u8]), Box<dyn std::error::Error>> {
    let (accounts_num, tx_body_remainder) = read_compact_array_len(tx_body_remainder, "Accounts")?;
    let len_accounts_array = LEN_SOL_ACCOUNT_KEY_BYTES * accounts_num;
    validate_length(tx_body_remainder, len_accounts_array, "Accounts")?;
    let mut pubkeys: Vec<Pubkey> = Vec::with_capacity(accounts_num);
    for key_bytes in tx_body_remainder[..len_accounts_array].chunks_exact(LEN_SOL_ACCOUNT_KEY_BYTES)
    {
        let mut pubkey_sized_bytes = [0u8; LEN_SOL_ACCOUNT_KEY_BYTES];
        pubkey_sized_bytes.copy_from_slice(key_bytes);
        pubkeys.push(Pubkey::new_from_array(pubkey_sized_bytes));
    }
    Ok((pubkeys, &tx_body_remainder[len_accounts_array..]))
}

/*
Parse Block Hash
- This function parses the recent block hash included in the transaction
*/
fn parse_block_hash(tx_body_remainder: &[u8]) -> Result<(Hash, &[u8]), Box<dyn std::error::Error>> {
    validate_length(tx_body_remainder, LEN_SOL_ACCOUNT_KEY_BYTES, "Block Hash")?;
    let hash_bytes: &[u8] = &tx_body_remainder[0..LEN_SOL_ACCOUNT_KEY_BYTES];
    let block_hash = Hash::new_from_array(hash_bytes.try_into()?);
    Ok((
        block_hash,
        &tx_body_remainder[LEN_SOL_ACCOUNT_KEY_BYTES..tx_body_remainder.len()],
    ))
}

/*
Parse Instructions
- This function parses all instructions included in the transaction and creates a vector of Compiled Instruction objects as specified by the Solana SDK
*/
#[allow(clippy::type_complexity)]
fn parse_instructions(
    tx_body_remainder: &[u8],
) -> Result<(Vec<CompiledInstruction>, &[u8]), Box<dyn std::error::Error>> {
    let (insts_num, tx_body_remainder) =
        read_compact_u16(tx_body_remainder).and_then(|(length, remaining_bytes)| {
            verify_compact16_max_length(length, remaining_bytes, "Instructions")
        })?;
    let mut compiled_insts: Vec<CompiledInstruction> = Vec::with_capacity(insts_num);
    let mut parsed_tx_body_remainder = tx_body_remainder;
    for _ in 0..insts_num {
        let (new_inst, remainder_bytes) = parse_single_instruction(parsed_tx_body_remainder)?;
        parsed_tx_body_remainder = remainder_bytes;
        compiled_insts.push(new_inst);
    }
    Ok((compiled_insts, parsed_tx_body_remainder))
}

/*
Parse Single Instruction
- This function parses a single instruction in a solana transaction
*/
fn parse_single_instruction(
    tx_body_remainder: &[u8],
) -> Result<(CompiledInstruction, &[u8]), Box<dyn std::error::Error>> {
    validate_length(
        tx_body_remainder,
        LEN_ARRAY_HEADER_BYTES,
        "Instruction Program Index",
    )?;
    let program_id_index = tx_body_remainder[0];
    let (accounts, tx_body_remainder) = parse_compact_array_of_bytes(
        &tx_body_remainder[LEN_ARRAY_HEADER_BYTES..tx_body_remainder.len()],
        "Instruction Account Indexes",
    )?;
    let (data, tx_body_remainder) =
        parse_compact_array_of_bytes(tx_body_remainder, "Instruction Data")?;
    let instruction = CompiledInstruction {
        program_id_index,
        accounts,
        data,
    };
    Ok((instruction, tx_body_remainder))
}

/*
Parse Address Table Lookups
- This function parses all address table lookups included in the transaction into a vector of MessageAddressTableLookup objects as described by the Solana SDK
*/
#[allow(clippy::type_complexity)]
fn parse_address_table_lookups(
    tx_body_remainder: &[u8],
) -> Result<(Vec<MessageAddressTableLookup>, &[u8]), Box<dyn std::error::Error>> {
    let (lookups_num, mut parsed_remainder) =
        read_compact_array_len(tx_body_remainder, "Address Table Lookups")?;
    let mut lookups: Vec<MessageAddressTableLookup> = Vec::with_capacity(lookups_num);
    for _ in 0..lookups_num {
        let (new_lookup, remainder_bytes) = parse_single_address_table_lookup(parsed_remainder)?;
        parsed_remainder = remainder_bytes;
        lookups.push(new_lookup);
    }
    Ok((lookups, parsed_remainder))
}

/*
Parse Single Address Table Lookup
- This function parses a single adress table lookup into a MessageAddressTableLookup object from the Solana SDK
*/
fn parse_single_address_table_lookup(
    tx_body_remainder: &[u8],
) -> Result<(MessageAddressTableLookup, &[u8]), Box<dyn std::error::Error>> {
    validate_length(
        tx_body_remainder,
        LEN_SOL_ACCOUNT_KEY_BYTES,
        "Address Table Lookup Program Account Key",
    )?;
    let mut pubkey_sized_bytes = [0u8; LEN_SOL_ACCOUNT_KEY_BYTES];
    pubkey_sized_bytes.copy_from_slice(&tx_body_remainder[0..LEN_SOL_ACCOUNT_KEY_BYTES]);
    let lookup_table_key = Pubkey::new_from_array(pubkey_sized_bytes);
    let (writable_indexes, remainder) = parse_compact_array_of_bytes(
        &tx_body_remainder[LEN_SOL_ACCOUNT_KEY_BYTES..tx_body_remainder.len()],
        "Address Table Lookup Writable Indexes",
    )?;
    let (readonly_indexes, tx_body_remainder) =
        parse_compact_array_of_bytes(remainder, "Address Table Lookup Read-Only Indexes")?;
    let lookup = MessageAddressTableLookup {
        account_key: lookup_table_key,
        writable_indexes,
        readonly_indexes,
    };
    Ok((lookup, tx_body_remainder))
}

/*
Parse Compact Array of Bytes
- Context: there are various cases in a solana transaction where a compact array of bytes is included with the first byte being how many bytes there are in the array. These byte arrays include Instruction account indexes and the instruction data
- This method parses a compact array of individual bytes
*/
#[allow(clippy::type_complexity)]
fn parse_compact_array_of_bytes<'a>(
    tx_body_remainder: &'a [u8],
    section: &str,
) -> Result<(Vec<u8>, &'a [u8]), Box<dyn std::error::Error>> {
    validate_length(
        tx_body_remainder,
        LEN_ARRAY_HEADER_BYTES,
        &format!("{section} Array Header"),
    )?;
    let (length, tx_body_remainder) = read_compact_u16(tx_body_remainder)?;
    let parse_len = length * LEN_ARRAY_HEADER_BYTES;
    validate_length(tx_body_remainder, parse_len, &format!("{section} Array"))?;
    let bytes: Vec<u8> = tx_body_remainder[0..parse_len].to_vec();
    Ok((
        bytes,
        &tx_body_remainder[parse_len..tx_body_remainder.len()],
    ))
}

/*
Read Compact u16
- Context: compact arrays in Solana begin with a compact-u16 multi-byte header
- A compact-u16 multibyte header consists of 1-3 bytes.
- Each byte in compact-u16 (except the 3rd byte, if there is one) has its MOST SIGNIFICANT BIT set as a "continuation bit" where 1 = continue (as in there will be another byte) and 0 = don't continue
- The remaining 7 bits are the data bits to be included in the bit representation of the final u16 number (except for the case in which there is a 3rd byte, in which case there is NO continuation bit and only 2 data bits, because 7 + 7 + 2 = 16)
- In other words, while parsing a byte that is part of a compact-u16, if the first bit is 1, then there will be a next byte (unless it is the 3rd bit, then the first bit being a 1 is erroneous and malformatted)
- FINALLY -- if the final format is zzyyyyyyyxxxxxxx it is represented in compactu16 as 1xxxxxxx1yyyyyyy000000zz
- In a 3 byte representation, the first byte has the 7 least significant digits, and the 3rd byte has the two most significant digits of the final u16
*/
fn read_compact_u16(
    tx_body_remainder: &[u8],
) -> Result<(usize, &[u8]), Box<dyn std::error::Error>> {
    let mut value = 0u16;
    let mut shift = 0;
    let mut bytes_read = 0;

    loop {
        // Check if there are enough bytes
        if bytes_read >= tx_body_remainder.len() {
            return Err(
                "error parsing unsigned transaction: unable to parse compact array header, not enough bytes".into()
            );
        }

        let byte = tx_body_remainder[bytes_read];
        bytes_read += 1;

        // if we're on the 3rd byte, and the any bits other than the two least significant bits are set, this is an error
        if shift == 14 && (byte & 0xfc) != 0 {
            return Err(
                "error parsing unsigned transaction: third byte in compact u16 has more than it's 2 least significant bits set".into()
            );
        }

        // a zero byte after a continuation bit adds nothing: the same value has a shorter encoding, which the Solana runtime rejects as an alias
        if bytes_read > 1 && byte == 0 {
            return Err(
                "error parsing unsigned transaction: compact u16 is not minimally encoded".into(),
            );
        }

        // remove the continuation bit from the new byte and shift it over by the correct amount to put it in the final bit representation of the u16 number
        value |= u16::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok((
                value as usize,
                &tx_body_remainder[bytes_read..tx_body_remainder.len()],
            ));
        }

        // increasing the shift of the digits in the next byte by 7 as in the description above this method
        shift += 7;
    }
}

// SplInstructionData represents parsed instruction data of an instruction to the solana token program or the token 2022 program
enum SplInstructionData {
    Transfer { amount: u64 },
    TransferChecked { amount: u64, decimals: u8 },
    TransferCheckedWithFee { amount: u64, decimals: u8, fee: u64 },
    Unsupported,
}

impl SplInstructionData {
    // Reference for instruction data parsing code: https://docs.rs/spl-token/latest/src/spl_token/instruction.rs.html#476
    fn parse_spl_transfer_data(
        instruction_data: &[u8],
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let (&tag, rest) = instruction_data
            .split_first()
            .ok_or("error while parsing spl instruction data header")?;
        Ok(match tag {
            3 => {
                let (amount, _rest) = unpack_u64(rest)
                    .map_err(|_| "error while parsing spl instruction Transfer -- amount")?;
                Self::Transfer { amount }
            }
            12 => {
                let (amount, rest) = unpack_u64(rest)
                    .map_err(|_| "error while parsing spl instruction TransferChecked -- amount")?;
                let (&decimals, _rest) = rest
                    .split_first()
                    .ok_or("error while parsing spl instruction TransferChecked -- decimals")?;
                Self::TransferChecked { amount, decimals }
            }
            26 => {
                let (&transfer_fee_tag, rest) = rest.split_first().ok_or("error while parsing spl instruction TransferCheckedWithFee -- instruction index")?;
                // Given the extension prefix of 26 ensure that we're calling instruciton 01, which is TransferCheckedWithFee
                let (amount, decimals, fee) = match transfer_fee_tag {
                    1 => {
                        let (amount, rest) = unpack_u64(rest).map_err(|_| {
                            "error while parsing spl instruction TransferCheckedWithFee -- amount"
                        })?;
                        let (&decimals, rest) = rest.split_first().ok_or("error while parsing spl instruction TransferCheckedWithFee -- decimals")?;
                        let (fee, _rest) = unpack_u64(rest).map_err(|_| {
                            "error while parsing spl instruction TransferCheckedWithFee -- fee"
                        })?;
                        (amount, decimals, fee)
                    }
                    _ => return Ok(Self::Unsupported),
                };
                Self::TransferCheckedWithFee {
                    amount,
                    decimals,
                    fee,
                }
            }
            _ => Self::Unsupported,
        })
    }
}

fn unpack_u64(input: &[u8]) -> Result<(u64, &[u8]), Box<dyn std::error::Error>> {
    let value = input
        .get(..8)
        .and_then(|slice| slice.try_into().ok())
        .map(u64::from_le_bytes)
        .ok_or("error parsing u64 in spl instruction")?;
    Ok((value, &input[8..]))
}

// Each signature is a Vec<u8> of 64 bytes
pub type Signature = Vec<u8>;

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct SolanaTransaction {
    message: VersionedMessage,
    signatures: Vec<Signature>,
    custom_idl_records: HashMap<String, IdlRecord>,
}
impl SolanaTransaction {
    #[allow(dead_code)] // Kept for backwards compatibility, use new_with_idls
    pub fn new(
        hex_tx: &str,
        full_transaction: bool,
        custom_idls: Option<HashMap<String, (String, bool)>>,
    ) -> Result<Self, Box<dyn Error>> {
        parse_solana_transaction(hex_tx, full_transaction, custom_idls)
    }

    pub fn new_with_idls(
        hex_tx: &str,
        full_transaction: bool,
        custom_idls: Option<HashMap<String, CustomIdlConfig>>,
    ) -> Result<Self, Box<dyn Error>> {
        parse_solana_transaction_with_idls(hex_tx, full_transaction, custom_idls)
    }

    fn all_account_key_strings(&self) -> Vec<String> {
        self.message
            .static_account_keys()
            .to_vec()
            .iter()
            .map(std::string::ToString::to_string)
            .collect()
    }

    fn all_invoked_programs(&self) -> Vec<String> {
        let mut invoked_programs: Vec<Pubkey> = vec![];
        let accts = self.message.static_account_keys();
        for (i, a) in accts.iter().enumerate() {
            if self.message.is_invoked(i) {
                invoked_programs.push(*a);
            }
        }
        invoked_programs
            .into_iter()
            .map(|i| i.to_string())
            .collect()
    }

    /*
    Context on Address Table Lookups
    - Address table lookups are included in Solana V0 transactions in the following way:
    ADDRESS TABLE LOOKUP OBJECT
    - account key: this is the FULL account key pointing to the address lookup table
    - writable_indexes: this is an array of all indexes (each index is represented by 1 byte) in the address lookup table that we want to include as WRITABLE addresses
    - readonly_indexes: this is an array of all indexes (each index is represented by 1 byte) in the address lookup table that we want to include as READ ONLY addresses

    Context on Address Table Lookup RESOLUTION PROCESS
    - In Solana transactions every single instruction contains an array of account INDEXES, and each index needs to be resolved to something
    - In Legacy transactions, that index is just used to index into the array of static accounts already fully included in the transaction -- plain and simple
    - However, in V0 transactions the index is supposed to index into an array that's actually a CONCATENATION of the static account keys included AND all address table lookups (concatenated in a particular order, explained next)
    - Specifically the concatenated array is --> [All Static Keys] + [All WRITABLE address table lookups] + [All READ ONLY address table lookups] IN THAT ORDER
    - IMPORTANT NOTE: if there are multiple address table lookup objects included in a transaction, the writable indexes from each lookup are concatenated IN ORDER of the address table lookups array, THEN we go back around and concatenate all the read only addresses, again in the same order

    EXAMPLE
    Lets create a transaction and name each portion of our accounts array as a variable. Lets say this transaction has:
    - 5 static addresses included --> (lets name this portion: a)
    - 2 address lookup table objects (lets call them ALT's)
        - ALT #1 includes:
            - 5 writable indexes (lets name this portion: b)
            - 5 read only indexes (lets name this portion: c)
        - ALT #2 includes:
            - 3 writable indexes (lets name this portion: d)
            - 3 read only indexes (lets name this portion: e)

    The concatenated array in order would be --> a + b + d + c + e

    lets say an instruction references address at index 16 (the 17th address in this array)
    - This would resolve to the 4th READ ONLY address lookup in ALT #1 (a=5, b=5, d=3, and then the 4th address in c would be at index 16)
    */
    fn resolve_address_table_lookup(
        &self,
        index: usize,
    ) -> Result<SolanaSingleAddressTableLookup, Box<dyn Error>> {
        match &self.message {
            VersionedMessage::Legacy(_) => {
                Err("legacy transaction instruction account index out of bounds".into())
            }
            VersionedMessage::V1(_) => {
                Err("v1 transaction instruction account index out of bounds".into())
            }
            VersionedMessage::V0(message) => {
                let lookup_index = index - message.account_keys.len();
                let mut num_parsed_indexes = 0;

                // Go through writable indexes first
                for l in message.address_table_lookups.clone() {
                    if lookup_index < (num_parsed_indexes + l.writable_indexes.len()) {
                        return Ok(SolanaSingleAddressTableLookup {
                            address_table_key: l.account_key.to_string(),
                            index: i32::from(l.writable_indexes[lookup_index - num_parsed_indexes]),
                            writable: true,
                        });
                    }
                    num_parsed_indexes += l.writable_indexes.len();
                }

                // Go through readable indexes next
                for l in message.address_table_lookups.clone() {
                    if lookup_index < (num_parsed_indexes + l.readonly_indexes.len()) {
                        return Ok(SolanaSingleAddressTableLookup {
                            address_table_key: l.account_key.to_string(),
                            index: i32::from(l.readonly_indexes[lookup_index - num_parsed_indexes]),
                            writable: false,
                        });
                    }
                    num_parsed_indexes += l.readonly_indexes.len();
                }
                Err("versioned transaction instruction account index out of bounds".into())
            }
        }
    }

    #[allow(clippy::type_complexity)]
    fn all_instructions_and_transfers(
        &self,
    ) -> Result<
        (Vec<SolanaInstruction>, Vec<SolTransfer>, Vec<SplTransfer>),
        Box<dyn std::error::Error>,
    > {
        // use the sanitize message to check for malformed transactions
        self.message.sanitize().map_err(|e| {
            Box::<dyn std::error::Error>::from(format!("Solana transaction message failed sanitization check while parsing instructions: {}", e))
        })?;
        let mut instructions: Vec<SolanaInstruction> = vec![];
        let mut transfers: Vec<SolTransfer> = vec![];
        let mut spl_transfers: Vec<SplTransfer> = vec![];
        for i in self.message.instructions() {
            // all_transaction_addresses contains all addresses (both static and table lookups) for the transaction
            let mut all_transaction_addresses: Vec<AccountAddress> = vec![];

            // The arrays below separately parse the different types of transaction accounts into two separate arrays -- either static or table lookups
            let mut static_accounts: Vec<SolanaAccount> = vec![];
            let mut atlu_addresses: Vec<SolanaSingleAddressTableLookup> = vec![];
            for a in i.accounts.clone() {
                // if the index is out of bounds of the static account keys array it is an address lookup table (only for versioned transactions)
                if a as usize >= self.message.static_account_keys().len() {
                    let atlu = self.resolve_address_table_lookup(a as usize)?;
                    // push the parsed address table lookup to both the lookups array AND the combined all transaction address array
                    atlu_addresses.push(atlu.clone());
                    all_transaction_addresses
                        .push(AccountAddress::AddressTableLookUp(atlu.clone()));
                    continue;
                }
                let account_key = self
                    .message
                    .static_account_keys()
                    .get(a as usize)
                    .ok_or("instruction account index out of bounds for account keys array")?
                    .to_string();
                let acct = SolanaAccount {
                    account_key,
                    signer: self.message.is_signer(a as usize),
                    writable: self.message.is_maybe_writable_with_reserved_addresses(
                        a as usize,
                        None::<&HashSet<Pubkey>>,
                    ),
                };
                // push the parsed static account to both the static account array AND the combined all transaction address array
                static_accounts.push(acct.clone());
                all_transaction_addresses.push(AccountAddress::Static(acct.clone()));
            }
            // Make sure that program id is a statically included address -- Including program ID's as Address Table Lookups is INVALID
            if i.program_id_index as usize >= self.message.static_account_keys().len() {
                return Err(Box::<dyn std::error::Error>::from(
                    "Solana Instruction program index must be within static account keys",
                ));
            }
            let program_key = i.program_id(self.message.static_account_keys()).to_string();

            match program_key.as_str() {
                SOL_SYSTEM_PROGRAM_KEY => {
                    let system_instruction: SystemInstruction = bincode::deserialize(&i.data)
                        .map_err(|_| "could not parse system instruction")?;
                    if let SystemInstruction::Transfer { lamports } = system_instruction {
                        // NOTE: While Solana system program Transfer instructions require 2 addresses (from and to), the Solana runtime is permissive and allows for the instructions to include more than 2 addresses
                        // In the case that more than 2 addresses are included, they are ignored by the Solana runtime, so the same is done here
                        // A third address being included may happen due to SDK artifacts, or to store state for some unconventional flows
                        // Notably, transactions generated by Jupiter for limit order v2 deposits include these -- https://dev.jup.ag/api-reference/trigger/v2/deposit-craft
                        if all_transaction_addresses.len() < 2 {
                            return Err(Box::<dyn std::error::Error>::from("System Program Transfer Instruction should have at least 2 arguments"));
                        }
                        let transfer = SolTransfer {
                            amount: lamports.to_string(),
                            from: all_transaction_addresses[0].to_string(), // the "from" address is the address at index 0 in the address parameter array in a Sol transfer
                            to: all_transaction_addresses[1].to_string(), // the "to" address is the address at index 1 in the address parameter array in a Sol transfer
                        };
                        transfers.push(transfer);
                    }
                }
                TOKEN_PROGRAM_KEY => {
                    let token_program_instruction: SplInstructionData =
                        SplInstructionData::parse_spl_transfer_data(&i.data)?;
                    if let Some(spl_transfer) = self.parse_spl_instruction_data(
                        token_program_instruction,
                        all_transaction_addresses.clone(),
                    )? {
                        spl_transfers.push(spl_transfer);
                    }
                }
                TOKEN_2022_PROGRAM_KEY => {
                    let token_program_22_instruction: SplInstructionData =
                        SplInstructionData::parse_spl_transfer_data(&i.data)?;
                    if let Some(spl_transfer) = self.parse_spl_instruction_data(
                        token_program_22_instruction,
                        all_transaction_addresses.clone(),
                    )? {
                        spl_transfers.push(spl_transfer);
                    }
                }
                _ => {}
            }

            let (parsed_inst_option, idl_parse_error) = parse_idl(
                &program_key,
                &all_transaction_addresses,
                i,
                &self.custom_idl_records,
            )?;

            let instruction_data_hex: String = hex::encode(&i.data);
            let inst = SolanaInstruction {
                program_key,
                accounts: static_accounts,
                instruction_data_hex,
                address_table_lookups: atlu_addresses,
                parsed_instruction: parsed_inst_option,
                idl_parse_error,
            };
            instructions.push(inst);
        }
        Ok((instructions, transfers, spl_transfers))
    }

    // Parse Instruction to Solana Token Program OR Solana Token Program 2022 and return something if it is an SPL transfer
    fn parse_spl_instruction_data(
        &self,
        token_instruction: SplInstructionData,
        all_transaction_addresses: Vec<AccountAddress>,
    ) -> Result<Option<SplTransfer>, Box<dyn std::error::Error>> {
        if let SplInstructionData::Transfer { amount } = token_instruction {
            let signers = self.get_spl_multisig_signers_if_exist(&all_transaction_addresses, 3)?;
            let spl_transfer = SplTransfer {
                amount: amount.to_string(),
                from: all_transaction_addresses[0].to_string(), // the "from" address is the address at index 0 in the address parameter array in an SPL Transfer Instruction
                to: all_transaction_addresses[1].to_string(), // the "to" address is the address at index 1 in the address parameter array in an SPL Transfer Instruction
                owner: all_transaction_addresses[2].to_string(), // the "owner" address is the address at index 2 in the address parameter array in an SPL Transfer Instruction
                signers,
                decimals: None,
                fee: None,
                token_mint: None,
            };
            return Ok(Some(spl_transfer));
        } else if let SplInstructionData::TransferChecked { amount, decimals } = token_instruction {
            let signers = self.get_spl_multisig_signers_if_exist(&all_transaction_addresses, 4)?;
            let spl_transfer = SplTransfer {
                amount: amount.to_string(),
                from: all_transaction_addresses[0].to_string(), // the "from" address is the address at index 0 in the address parameter array in an SPL TransferChecked Instruction
                token_mint: Some(all_transaction_addresses[1].to_string()), // the "token_mint" address is the address at index 1 in the address parameter array in a SPL TransferChecked Instruction
                to: all_transaction_addresses[2].to_string(), // the "to" address is the address at index 2 in the address parameter array in a SPL TransferChecked Instruction
                owner: all_transaction_addresses[3].to_string(), // the "owner" address is the address at index 3 in the address parameter array in a SPL TransferChecked Instruction
                signers,
                decimals: Some(decimals.to_string()),
                fee: None,
            };
            return Ok(Some(spl_transfer));
        } else if let SplInstructionData::TransferCheckedWithFee {
            amount,
            decimals,
            fee,
        } = token_instruction
        {
            let signers = self.get_spl_multisig_signers_if_exist(&all_transaction_addresses, 4)?;
            let spl_transfer = SplTransfer {
                amount: amount.to_string(),
                from: all_transaction_addresses[0].to_string(), // the "from" address is the address at index 0 in the address parameter array in a SPL TransferCheckedWithFee Instruction
                token_mint: Some(all_transaction_addresses[1].to_string()), // the "token_mint" address is the address at index 1 in the address parameter array in a SPL TransferCheckedWithFee Instruction
                to: all_transaction_addresses[2].to_string(), // the "to" address is the address at index 2 in the address parameter array in a SPL TransferCheckedWithFee Instruction
                owner: all_transaction_addresses[3].to_string(), // the "owner" address is the address at index 3 in the address parameter array in a SPL TransferCheckedWithFee Instruction
                signers,
                decimals: Some(decimals.to_string()),
                fee: Some(fee.to_string()),
            };
            return Ok(Some(spl_transfer));
        }
        Ok(None)
    }

    fn get_spl_multisig_signers_if_exist(
        &self,
        all_transaction_addresses: &[AccountAddress],
        num_accts_before_signer: usize,
    ) -> Result<Vec<String>, Box<dyn std::error::Error>> {
        if all_transaction_addresses.len() < num_accts_before_signer {
            return Err(
                "invalid number of accounts provided for spl token transfer instruction".into(),
            );
        }
        Ok(all_transaction_addresses[num_accts_before_signer..]
            .iter()
            .map(|a| a.to_string())
            .collect())
    }

    fn recent_blockhash(&self) -> String {
        self.message.recent_blockhash().to_owned().to_string()
    }

    fn address_table_lookups(&self) -> Vec<SolanaAddressTableLookup> {
        match self.message.address_table_lookups() {
            Some(address_table_lookups) => address_table_lookups
                .to_vec()
                .iter()
                .map(|a| SolanaAddressTableLookup {
                    address_table_key: a.account_key.to_string(),
                    writable_indexes: a
                        .writable_indexes
                        .iter()
                        .map(|a| i32::from(a.to_owned()))
                        .collect(),
                    readonly_indexes: a
                        .readonly_indexes
                        .iter()
                        .map(|a| i32::from(a.to_owned()))
                        .collect(),
                })
                .collect(),
            None => vec![],
        }
    }

    fn transaction_config(&self) -> Option<SolanaTransactionConfig> {
        let VersionedMessage::V1(message) = &self.message else {
            return None;
        };
        Some(SolanaTransactionConfig {
            priority_fee_lamports: message.config.priority_fee,
            compute_unit_limit: message.config.compute_unit_limit,
            loaded_accounts_data_size_limit: message.config.loaded_accounts_data_size_limit,
            heap_size: message.config.heap_size,
        })
    }

    fn signatures(&self) -> Result<Vec<String>, Box<dyn Error>> {
        Ok(self
            .signatures
            .iter()
            .map(|sig| sig.iter().map(|b| format!("{:02x}", b)).collect::<String>())
            .collect())
    }

    pub fn transaction_metadata(&self) -> Result<SolanaMetadata, Box<dyn Error>> {
        let (instructions, transfers, spl_transfers) = self.all_instructions_and_transfers()?;
        let signatures = self.signatures()?;
        Ok(SolanaMetadata {
            signatures,
            account_keys: self.all_account_key_strings(),
            address_table_lookups: self.address_table_lookups(),
            recent_blockhash: self.recent_blockhash(),
            program_keys: self.all_invoked_programs(),
            instructions,
            transfers,
            spl_transfers,
            transaction_config: self.transaction_config(),
        })
    }
}

/// Parses instruction data using the IDL for the given program.
/// IDLs are embedded at compile time - no file system access required.
///
/// Returns `Ok((parsed, None))` on success, or `Ok((None, Some(error)))` when
/// IDL parsing fails in a structured way the caller can inspect.
fn parse_idl(
    program_key: &str,
    all_transaction_addresses: &[AccountAddress],
    inst: &CompiledInstruction,
    custom_idls: &HashMap<String, IdlRecord>,
) -> Result<(Option<SolanaParsedInstructionData>, Option<IdlParseError>), Box<dyn std::error::Error>>
{
    if let Some(idl_record) = custom_idls.get(program_key) {
        // Resolve which IDL to use (built-in or custom) - uses embedded IDLs,
        // borrowed, with the hash precomputed on the record or the cache.
        let (idl, idl_hash, idl_source) = match idl_parser::resolve_idl_ref(idl_record, program_key)
        {
            Ok(v) => v,
            Err(e) => {
                return Ok((None, Some(IdlParseError::IdlResolutionError(e.to_string()))));
            }
        };

        let instruction = match idl_parser::find_instruction_by_discriminator_ref(
            &inst.data,
            &idl.instructions,
        ) {
            Ok(v) => v,
            Err(e) => {
                return Ok((
                    None,
                    Some(IdlParseError::DiscriminatorNotFound(e.to_string())),
                ));
            }
        };

        // Parse data into args map
        let parsed_args = match idl_parser::parse_data_into_args(&inst.data, instruction, idl) {
            Ok(v) => v,
            Err(e) => {
                return Ok((
                    None,
                    Some(IdlParseError::DataParseError {
                        instruction_name: instruction.name.clone(),
                        error: e.to_string(),
                    }),
                ));
            }
        };

        // Create named accounts map
        let named_accounts =
            match idl_parser::create_accounts_map(all_transaction_addresses, instruction) {
                Ok(v) => v,
                Err(e) => {
                    return Ok((
                        None,
                        Some(IdlParseError::AccountsMapError {
                            instruction_name: instruction.name.clone(),
                            error: e.to_string(),
                        }),
                    ));
                }
            };

        if let Some(ref discriminator_bytes) = instruction.discriminator {
            return Ok((
                Some(SolanaParsedInstructionData {
                    program_call_args: parsed_args,
                    discriminator: hex::encode(discriminator_bytes),
                    instruction_name: instruction.name.clone(),
                    named_accounts,
                    idl_source,
                    idl_hash: idl_hash.into_owned(),
                }),
                None,
            ));
        }
        // We shouldn't get here because we found the instruction by the discriminator above
        return Err("attempted to parse IDL into instruction without discriminator".into());
    }
    Ok((None, None))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex_to_vec(inp: &str) -> Result<Vec<u8>, Box<dyn Error>> {
        let unsigned_tx_bytes: Vec<u8> = (0..inp.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&inp[i..i + 2], 16))
            .collect::<Result<Vec<u8>, _>>()
            .map_err(|_| "input provided is invalid when converted to bytes")?;
        Ok(unsigned_tx_bytes)
    }

    #[test]
    fn test_read_compact_u16() {
        // Test compact header with a single byte
        let test_input_1 = "05FFFFFFFFFF";
        let test_bytes_1 = hex_to_vec(test_input_1).unwrap();
        let (len_1, rem_1) = read_compact_u16(&test_bytes_1).unwrap();
        assert_eq!(len_1, 5);
        assert_eq!(rem_1, vec![0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);

        // Test compact header with two bytes
        let test_input_2 = "8001FFFFFFFFFF";
        let test_bytes_2 = hex_to_vec(test_input_2).unwrap();
        let (len_2, rem_2) = read_compact_u16(&test_bytes_2).unwrap();
        assert_eq!(len_2, 128);
        assert_eq!(rem_2, vec![0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);

        // Test compact header with 3 bytes (VALID)
        let test_input_3 = "808003FFFFFFFFFF";
        let test_bytes_3 = hex_to_vec(test_input_3).unwrap();
        let (len_3, rem_3) = read_compact_u16(&test_bytes_3).unwrap();
        assert_eq!(len_3, 49152);
        assert_eq!(rem_3, vec![0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);

        // Test compact header with 3 bytes (INVALID, last byte has more than the 2 least significant digits populated since 0x04 == 0000 0100)
        let test_input_4 = "808004FFFFFFFFFF";
        let test_bytes_4 = hex_to_vec(test_input_4).unwrap();
        let decoding_err_1 = read_compact_u16(&test_bytes_4).unwrap_err();
        assert_eq!(
            decoding_err_1.to_string(),
            "error parsing unsigned transaction: third byte in compact u16 has more than it's 2 least significant bits set",
        );

        // Test compact header with 2 bytes (INVALID, 2 continuation bytes but then nothing after)
        let test_input_5 = "8080";
        let test_bytes_5 = hex_to_vec(test_input_5).unwrap();
        let decoding_err_2 = read_compact_u16(&test_bytes_5).unwrap_err();
        assert_eq!(
            decoding_err_2.to_string(),
            "error parsing unsigned transaction: unable to parse compact array header, not enough bytes",
        );
    }

    #[test]
    fn parses_transaction_with_128_instructions() {
        let signer = Pubkey::new_unique();
        let recipient = Pubkey::new_unique();
        let system_program = Pubkey::new_from_array([0; 32]);
        let noop_program = Pubkey::new_unique();

        let mut transfer_data = 2u32.to_le_bytes().to_vec();
        transfer_data.extend_from_slice(&100u64.to_le_bytes());

        let mut instructions = vec![CompiledInstruction {
            program_id_index: 2,
            accounts: vec![0, 1],
            data: transfer_data,
        }];
        for _ in 1..128 {
            instructions.push(CompiledInstruction {
                program_id_index: 3,
                accounts: vec![],
                data: vec![],
            });
        }

        for message in [
            VersionedMessage::Legacy(LegacyMessage {
                header: MessageHeader {
                    num_required_signatures: 1,
                    num_readonly_signed_accounts: 0,
                    num_readonly_unsigned_accounts: 2,
                },
                account_keys: vec![signer, recipient, system_program, noop_program],
                recent_blockhash: Hash::default(),
                instructions: instructions.clone(),
            }),
            VersionedMessage::V0(VersionZeroMessage {
                header: MessageHeader {
                    num_required_signatures: 1,
                    num_readonly_signed_accounts: 0,
                    num_readonly_unsigned_accounts: 2,
                },
                account_keys: vec![signer, recipient, system_program, noop_program],
                recent_blockhash: Hash::default(),
                instructions,
                address_table_lookups: vec![],
            }),
        ] {
            let mut tx_bytes = vec![1u8];
            tx_bytes.extend_from_slice(&[0u8; LEN_SOL_SIGNATURE_BYTES]);
            tx_bytes.extend_from_slice(&message.serialize());

            let parsed_tx = SolanaTransaction::new(&hex::encode(tx_bytes), true, None).unwrap();
            let metadata = parsed_tx.transaction_metadata().unwrap();

            assert_eq!(metadata.instructions.len(), 128);
            assert_eq!(metadata.transfers.len(), 1);
            assert_eq!(metadata.transfers[0].from, signer.to_string());
            assert_eq!(metadata.transfers[0].to, recipient.to_string());
            assert_eq!(metadata.transfers[0].amount, "100");
        }
    }

    #[test]
    fn rejects_transaction_with_inflated_instruction_count() {
        let signer = Pubkey::new_unique();
        let recipient = Pubkey::new_unique();
        let system_program = Pubkey::new_from_array([0; 32]);

        let mut transfer_data = 2u32.to_le_bytes().to_vec();
        transfer_data.extend_from_slice(&100u64.to_le_bytes());

        let message = VersionedMessage::Legacy(LegacyMessage {
            header: MessageHeader {
                num_required_signatures: 1,
                num_readonly_signed_accounts: 0,
                num_readonly_unsigned_accounts: 1,
            },
            account_keys: vec![signer, recipient, system_program],
            recent_blockhash: Hash::default(),
            instructions: vec![CompiledInstruction {
                program_id_index: 2,
                accounts: vec![0, 1],
                data: transfer_data,
            }],
        });

        let mut message_bytes = message.serialize();
        let instruction_count_offset = LEN_MESSAGE_HEADER_BYTES
            + LEN_ARRAY_HEADER_BYTES
            + (3 * LEN_SOL_ACCOUNT_KEY_BYTES)
            + LEN_SOL_ACCOUNT_KEY_BYTES;
        message_bytes[instruction_count_offset] = 0x7f;

        let mut tx_bytes = vec![1u8];
        tx_bytes.extend_from_slice(&[0u8; LEN_SOL_SIGNATURE_BYTES]);
        tx_bytes.extend_from_slice(&message_bytes);

        let error = SolanaTransaction::new(&hex::encode(tx_bytes), true, None).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Error parsing full transaction. If this is just a message instead of a full transaction, parse using the --message flag. Parsing Error: \"error parsing unsigned transaction: indicated compact-encoded array length 127 exceeds transaction byte length 17 for Instructions\""
        );
    }

    #[test]
    fn solana_fuzzer_regression_test1() {
        // This test tests fixes for inputs that would potentially cause Panics in the Solana Parser

        // Test 1: Empty input to parse_solana_transaction()
        let unsigned_tx_too_short1 = "";
        let empty_err = parse_solana_transaction(unsigned_tx_too_short1, false, None).unwrap_err();
        assert_eq!(
            empty_err.to_string(),
            "unsigned Solana transaction provided must be non-empty"
        );
        let unsigned_tx_too_short2 = "0x";
        let empty_err = parse_solana_transaction(unsigned_tx_too_short2, false, None).unwrap_err();
        assert_eq!(
            empty_err.to_string(),
            "unsigned Solana transaction provided is invalid hex"
        );
    }

    #[test]
    fn solana_fuzzer_regression_test2() {
        // Test 2: Parsing hex bytes with characters with multi-byte widths
        let unsigned_tx_2 = ".ё%";
        let empty_err = parse_solana_transaction(unsigned_tx_2, false, None).unwrap_err();
        assert_eq!(
            empty_err.to_string(),
            "unsigned Solana transaction provided is invalid hex"
        );
    }

    #[test]
    fn solana_fuzzer_regression_test3() {
        // Test 3: fatal problem with the Solana instruction parsing

        // data extracted from fuzz case
        let unsigned_tx_instruction_problem1_raw = vec![
            0x01, 0x01, 0x03, 0x00, 0x0a, 0x0a, 0x00, 0x00, 0x80, 0x00, 0x00, 0x00, 0x66, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x8e, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x82, 0x82, 0x82, 0x82, 0x82, 0x82, 0x82, 0x00, 0x00, 0xf1, 0xf1,
            0xf1, 0xf1, 0xf1, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80, 0x00, 0x00, 0x00,
            0x66, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x8e, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x82, 0x82, 0x82, 0x82, 0x82, 0x82, 0x82, 0x00, 0x00,
            0xf1, 0xf1, 0xf1, 0xf1, 0xf1, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0xef, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        let unsigned_tx_instruction_problem1_hex_string =
            hex::encode(&unsigned_tx_instruction_problem1_raw);
        let unsigned_tx_instruction_problem1 =
            parse_solana_transaction(&unsigned_tx_instruction_problem1_hex_string, true, None)
                .unwrap();

        // symptom: this panics with "index out of bounds: the len is 0 but the index is 0"
        let fuzz_err = unsigned_tx_instruction_problem1
            .all_instructions_and_transfers()
            .unwrap_err();

        assert_eq!(
            fuzz_err.to_string(),
            "Solana transaction message failed sanitization check while parsing instructions: index out of bounds"
        );
    }

    #[test]
    fn solana_fuzzer_regression_test4() {
        // Test 4: fatal problem with the Solana instruction parsing

        // data extracted from fuzz case
        let unsigned_tx_instruction_problem2_string = String::from_utf8(vec![
            0x30, 0x30, 0x30, 0x30, 0x30, 0x31, 0x30, 0x30, 0x30, 0x31, 0x30, 0x30, 0x30, 0x30,
            0x30, 0x30, 0x30, 0x30, 0x30, 0x35, 0x46, 0x46, 0x46, 0x46, 0x46, 0x46, 0x46, 0x46,
            0x46, 0x46, 0x30, 0x30, 0x30, 0x31, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30,
            0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30,
            0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30,
            0x30, 0x30, 0x30, 0x30, 0x30, 0x35, 0x46, 0x46, 0x46, 0x46, 0x46, 0x46, 0x46, 0x46,
            0x46, 0x46, 0x30, 0x30, 0x30, 0x31, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30,
            0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x35, 0x46, 0x46, 0x46, 0x46, 0x46, 0x46, 0x46,
            0x46, 0x46, 0x46, 0x30, 0x30, 0x30, 0x31, 0x30, 0x30, 0x30, 0x31, 0x30, 0x30, 0x30,
            0x30, 0x46, 0x46, 0x46, 0x46, 0x46, 0x46, 0x46, 0x46, 0x46, 0x30, 0x30, 0x30, 0x31,
            0x30, 0x30, 0x30, 0x31, 0x30, 0x30, 0x30, 0x30,
        ])
        .unwrap();
        let unsigned_tx_instruction_problem2 =
            parse_solana_transaction(&unsigned_tx_instruction_problem2_string, true, None).unwrap();

        // symptom: this panics with "attempt to subtract with overflow"
        let fuzz_err = unsigned_tx_instruction_problem2
            .all_instructions_and_transfers()
            .unwrap_err();

        assert_eq!(
            fuzz_err.to_string(),
            "Solana transaction message failed sanitization check while parsing instructions: index out of bounds"
        );
    }

    /// The compact-u16 encoding the Solana SDK writes for array lengths.
    fn compact_u16(mut value: u16) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let byte = (value & 0x7f) as u8;
            value >>= 7;
            if value == 0 {
                out.push(byte);
                return out;
            }
            out.push(byte | 0x80);
        }
    }

    /// A full transaction: `signatures` zeroed signatures, then the message.
    fn transaction_bytes(signatures: u16, message_bytes: &[u8]) -> Vec<u8> {
        let mut bytes = compact_u16(signatures);
        bytes.resize(
            bytes.len() + usize::from(signatures) * LEN_SOL_SIGNATURE_BYTES,
            0,
        );
        bytes.extend_from_slice(message_bytes);
        bytes
    }

    #[test]
    fn compact_u16_helper_matches_known_encodings() {
        assert_eq!(compact_u16(127), vec![0x7f]);
        assert_eq!(compact_u16(128), vec![0x80, 0x01]);
        assert_eq!(compact_u16(49152), vec![0x80, 0x80, 0x03]);
    }

    /// Signature, account key and lookup counts are compact-u16 too.
    #[test]
    fn two_byte_lengths_for_signatures_keys_and_lookups() {
        let message = VersionedMessage::V0(VersionZeroMessage {
            header: MessageHeader {
                num_required_signatures: 130,
                num_readonly_signed_accounts: 0,
                num_readonly_unsigned_accounts: 1,
            },
            account_keys: (0..131).map(|_| Pubkey::new_unique()).collect(),
            recent_blockhash: Hash::new_unique(),
            instructions: vec![CompiledInstruction {
                program_id_index: 130,
                accounts: vec![0, 131],
                data: vec![1],
            }],
            address_table_lookups: (0..130)
                .map(|_| MessageAddressTableLookup {
                    account_key: Pubkey::new_unique(),
                    writable_indexes: vec![],
                    readonly_indexes: vec![0],
                })
                .collect(),
        });
        let tx_hex = hex::encode(transaction_bytes(130, &message.serialize()));
        let Ok(parsed) = parse_solana_transaction(&tx_hex, true, None) else {
            panic!("130 signatures, keys and lookups must parse");
        };
        assert_eq!(parsed.message, message);
        assert_eq!(parsed.signatures.len(), 130);
    }

    /// A length padded with a zero continuation byte is rejected, as the
    /// Solana runtime does, so one value has one encoding.
    #[test]
    fn compact_u16_rejects_non_minimal_encodings() {
        for padded in ["8000", "ff00", "808000"] {
            let bytes = hex_to_vec(padded).unwrap();
            let err = read_compact_u16(&bytes).unwrap_err();
            assert_eq!(
                err.to_string(),
                "error parsing unsigned transaction: compact u16 is not minimally encoded",
                "{padded}"
            );
        }
    }

    /// A versioned prefix other than v0 and v1 is an error, not a legacy message.
    #[test]
    fn unsupported_message_versions_are_rejected() {
        let legacy = LegacyMessage {
            header: MessageHeader {
                num_required_signatures: 1,
                num_readonly_signed_accounts: 0,
                num_readonly_unsigned_accounts: 1,
            },
            account_keys: vec![Pubkey::new_unique(), Pubkey::new_unique()],
            recent_blockhash: Hash::new_unique(),
            instructions: vec![CompiledInstruction {
                program_id_index: 1,
                accounts: vec![0],
                data: vec![1],
            }],
        };
        let mut message_bytes = vec![0x82];
        message_bytes.extend(legacy.serialize());
        for (input, full_transaction) in [
            (message_bytes.clone(), false),
            (transaction_bytes(1, &message_bytes), true),
        ] {
            let Err(err) = parse_solana_transaction(&hex::encode(input), full_transaction, None)
            else {
                panic!("a v2 prefix must not parse");
            };
            assert_eq!(err.to_string(), "unsupported Solana message version 2");
        }
    }

    /// A v1 transaction built by solana-go, with 2 signers, 2 SOL transfers and every config field set.
    fn v1_fixture(field: &str) -> Vec<u8> {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("testdata/v1.json")).unwrap();
        hex::decode(fixture[field].as_str().unwrap()).unwrap()
    }

    fn parse_v1(bytes: &[u8], full_transaction: bool) -> Result<SolanaTransaction, Box<dyn Error>> {
        parse_solana_transaction(&hex::encode(bytes), full_transaction, None)
    }

    #[test]
    fn v1_transaction_and_message_parse_to_the_same_message() {
        let message_bytes = v1_fixture("message");
        let signed = v1_fixture("signed");
        let full = parse_v1(&signed, true).unwrap();
        let message = parse_v1(&message_bytes, false).unwrap();
        assert_eq!(full.message, message.message);
        assert_eq!(full.message.serialize(), message_bytes);
        assert!(message.signatures.is_empty());
        assert_eq!(full.signatures.concat(), signed[message_bytes.len()..]);

        let metadata = full.transaction_metadata().unwrap();
        assert_eq!(metadata.signatures.len(), 2);
        assert_eq!(metadata.transfers.len(), 2);
        assert_eq!(metadata.transfers[0].amount, "123");
        assert_eq!(metadata.transfers[1].amount, "456");
        assert_eq!(metadata.transfers[0].from, metadata.account_keys[0]);
        assert_eq!(metadata.transfers[0].to, metadata.account_keys[2]);
        assert!(metadata.address_table_lookups.is_empty());
        assert_eq!(
            metadata.transaction_config,
            Some(SolanaTransactionConfig {
                priority_fee_lamports: Some(5000),
                compute_unit_limit: Some(30_000),
                loaded_accounts_data_size_limit: Some(65_536),
                heap_size: Some(32_768),
            })
        );
    }

    /// The public entrypoint accepts v1, and unset config fields stay `None`.
    #[test]
    fn v1_unset_config_fields_are_none() {
        let VersionedMessage::V1(mut message) =
            parse_v1(&v1_fixture("message"), false).unwrap().message
        else {
            panic!("expected a v1 message");
        };
        message.config = v1::TransactionConfig::default();
        let message_hex = hex::encode(VersionedMessage::V1(message).serialize());
        let response = parse_transaction(message_hex, false, None).unwrap();
        let metadata = response
            .solana_parsed_transaction
            .payload
            .unwrap()
            .transaction_metadata
            .unwrap();
        assert_eq!(
            metadata.transaction_config,
            Some(SolanaTransactionConfig {
                priority_fee_lamports: None,
                compute_unit_limit: None,
                loaded_accounts_data_size_limit: None,
                heap_size: None,
            })
        );
    }

    /// The 4096-byte limit covers the signatures, in both input modes.
    #[test]
    fn v1_size_limit_includes_signatures() {
        let original_size = v1_fixture("unsigned").len();
        let VersionedMessage::V1(mut message) =
            parse_v1(&v1_fixture("message"), false).unwrap().message
        else {
            panic!("expected a v1 message");
        };
        let original_data_len = message.instructions[0].data.len();
        for size in [1233, 4096, 4097] {
            message.instructions[0].data = vec![0; size - original_size + original_data_len];
            let message_bytes = VersionedMessage::V1(message.clone()).serialize();
            let mut transaction = message_bytes.clone();
            transaction.resize(size, 0);
            assert_eq!(
                transaction.len() - message_bytes.len(),
                2 * LEN_SOL_SIGNATURE_BYTES
            );
            assert_eq!(parse_v1(&transaction, true).is_ok(), size <= 4096, "{size}");
            assert_eq!(
                parse_v1(&message_bytes, false).is_ok(),
                size <= 4096,
                "{size}"
            );
        }
    }

    #[test]
    fn v1_rejects_truncated_and_extra_bytes() {
        for (field, full_transaction) in [("unsigned", true), ("message", false)] {
            let bytes = v1_fixture(field);
            assert!(parse_v1(&bytes, full_transaction).is_ok());
            assert!(parse_v1(&bytes, !full_transaction).is_err());
            for length in 0..bytes.len() {
                assert!(
                    parse_v1(&bytes[..length], full_transaction).is_err(),
                    "{field} {length}"
                );
            }
            let mut extra = bytes;
            extra.push(0);
            assert!(parse_v1(&extra, full_transaction).is_err(), "{field}");
        }
    }

    #[test]
    fn v1_rejects_invalid_headers_and_masks() {
        // The smallest valid envelope: 1 signer, 1 account, no config and no instructions
        let mut valid = vec![0; LEN_V1_FIXED_HEADER_BYTES + LEN_SOL_ACCOUNT_KEY_BYTES];
        valid[0] = V1_TRANSACTION_INDICATOR;
        valid[1] = 1;
        valid[41] = 1;
        assert!(split_v1_transaction(&valid, false).is_ok());
        for (index, value, expected) in [
            (1, 0, "header"),
            (1, 13, "header"),
            (2, 1, "header"),
            (3, 1, "header"),
            (41, 0, "header"),
            (40, 65, "header"),
            (41, 65, "header"),
            (4, 1, "config mask"),
            (4, 2, "config mask"),
            (4, 32, "config mask"),
        ] {
            let mut invalid = valid.clone();
            invalid[index] = value;
            let err = split_v1_transaction(&invalid, false).unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("invalid v1 transaction {expected}"),
                "index={index}, value={value}"
            );
        }
    }

    /// Builds a v1 message with 1 instruction. It calls the last account, a read-only non-signer.
    fn v1_message(signers: u8, accounts: u8) -> v1::Message {
        v1::Message {
            header: MessageHeader {
                num_required_signatures: signers,
                num_readonly_signed_accounts: 0,
                num_readonly_unsigned_accounts: 1,
            },
            config: v1::TransactionConfig::default(),
            lifetime_specifier: Hash::new_unique(),
            account_keys: (0..accounts).map(|_| Pubkey::new_unique()).collect(),
            instructions: vec![CompiledInstruction {
                program_id_index: accounts - 1,
                accounts: vec![0],
                data: vec![],
            }],
        }
    }

    #[test]
    fn v1_accepts_maximum_header_counts() {
        let mut message = v1_message(12, 64);
        message.instructions = vec![message.instructions[0].clone(); 64];
        let bytes = VersionedMessage::V1(message).serialize();
        let metadata = parse_v1(&bytes, false)
            .unwrap()
            .transaction_metadata()
            .unwrap();
        assert_eq!(metadata.account_keys.len(), 64);
        assert_eq!(metadata.instructions.len(), 64);
    }

    #[test]
    fn v1_rejects_messages_that_fail_sanitization() {
        let valid = v1_message(1, 3);
        let mut account_out_of_range = valid.clone();
        account_out_of_range.instructions[0].accounts = vec![3];
        let mut program_out_of_range = valid.clone();
        program_out_of_range.instructions[0].program_id_index = 3;
        let mut duplicate_account = valid.clone();
        duplicate_account.account_keys[1] = duplicate_account.account_keys[0];
        let mut unaligned_heap = valid.clone();
        unaligned_heap.config.heap_size = Some(32 * 1024 + 1);

        let parse = |message| parse_v1(&VersionedMessage::V1(message).serialize(), false);
        assert!(parse(valid).is_ok());
        for (case, message) in [
            ("account out of range", account_out_of_range),
            ("program out of range", program_out_of_range),
            ("duplicate account", duplicate_account),
            ("unaligned heap size", unaligned_heap),
        ] {
            let err = parse(message).unwrap_err().to_string();
            assert!(err.contains("invalid v1 transaction: "), "{case}: {err}");
        }
    }

    #[test]
    fn transaction_config_is_none_before_v1() {
        let v1 = v1_message(1, 2);
        for message in [
            VersionedMessage::Legacy(LegacyMessage {
                header: v1.header,
                account_keys: v1.account_keys.clone(),
                recent_blockhash: Hash::default(),
                instructions: v1.instructions.clone(),
            }),
            VersionedMessage::V0(VersionZeroMessage {
                header: v1.header,
                account_keys: v1.account_keys.clone(),
                recent_blockhash: Hash::default(),
                instructions: v1.instructions.clone(),
                address_table_lookups: vec![],
            }),
        ] {
            let parsed =
                parse_solana_transaction(&hex::encode(message.serialize()), false, None).unwrap();
            assert_eq!(
                parsed.transaction_metadata().unwrap().transaction_config,
                None
            );
        }
    }

    /// `CreateAccountAllowPrefund` parses but is not listed in `transfers`, like `CreateAccount`.
    #[test]
    fn create_account_allow_prefund_is_not_a_transfer() {
        let system_program = Pubkey::new_from_array([0; 32]);
        let data = bincode::serialize(&SystemInstruction::CreateAccountAllowPrefund {
            lamports: 5,
            space: 0,
            owner: Pubkey::new_unique(),
        })
        .unwrap();
        assert_eq!(data[..4], 13u32.to_le_bytes());
        let message = VersionedMessage::Legacy(LegacyMessage {
            header: MessageHeader {
                num_required_signatures: 2,
                num_readonly_signed_accounts: 0,
                num_readonly_unsigned_accounts: 1,
            },
            account_keys: vec![Pubkey::new_unique(), Pubkey::new_unique(), system_program],
            recent_blockhash: Hash::new_unique(),
            instructions: vec![CompiledInstruction {
                program_id_index: 2,
                accounts: vec![1, 0],
                data,
            }],
        });
        let parsed =
            parse_solana_transaction(&hex::encode(message.serialize()), false, None).unwrap();
        let metadata = parsed.transaction_metadata().unwrap();
        assert_eq!(metadata.instructions.len(), 1);
        assert!(metadata.transfers.is_empty());
    }

    /// IDL parsing reads v1 instruction data larger than a whole legacy transaction.
    #[test]
    fn v1_idl_parsing_accepts_data_over_1232_bytes() {
        let program = Pubkey::new_unique();
        let idl = r#"{"instructions":[{"name":"write","discriminator":[1,2,3,4,5,6,7,8],"accounts":[],"args":[{"name":"data","type":"bytes"}]}],"types":[]}"#;
        let payload = vec![7u8; 3000];
        let mut data = vec![1, 2, 3, 4, 5, 6, 7, 8];
        data.extend(3000u32.to_le_bytes());
        data.extend(&payload);
        let message = VersionedMessage::V1(v1::Message {
            header: MessageHeader {
                num_required_signatures: 1,
                num_readonly_signed_accounts: 0,
                num_readonly_unsigned_accounts: 1,
            },
            config: v1::TransactionConfig::default(),
            lifetime_specifier: Hash::new_unique(),
            account_keys: vec![Pubkey::new_unique(), program],
            instructions: vec![CompiledInstruction {
                program_id_index: 1,
                accounts: vec![],
                data,
            }],
        });
        let idls = HashMap::from([(program.to_string(), (idl.to_string(), true))]);
        let parsed =
            SolanaTransaction::new(&hex::encode(message.serialize()), false, Some(idls)).unwrap();
        let instruction = parsed
            .transaction_metadata()
            .unwrap()
            .instructions
            .remove(0);
        assert_eq!(instruction.idl_parse_error, None);
        assert_eq!(
            instruction.parsed_instruction.unwrap().instruction_name,
            "write"
        );
    }

    /// A full transaction that ends after its signatures is an error, not an
    /// out-of-bounds read of the version byte.
    #[test]
    fn transaction_without_a_message_is_rejected() {
        let Err(err) = parse_solana_transaction("00", true, None) else {
            panic!("a transaction with no message must not parse");
        };
        assert_eq!(
            err.to_string(),
            "Unsigned transaction provided is incorrectly formatted, error while parsing Message Header"
        );
    }
}
