//! Checks the batch formats against `vectors/batch.json`, which
//! `tools/vectors/batch.ts` produces without this crate: every object must
//! encode to the same bytes, hash to the same id and decode back.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test code: a failed lookup must fail the test"
)]

use std::str::FromStr;

use alloy_primitives::{Address, B256, Bytes, U256, keccak256};
use alloy_sol_types::SolValue;
use borsh::{BorshDeserialize, BorshSerialize};
use gothamdex_types::FORMAT_VERSION;
use gothamdex_types::auth::{AuthScheme, SigScheme, SignedAction, verify};
use gothamdex_types::batch::{
    BlsSignature, Command, DecodeError, Deployment, Executed, FillCert, FormError, Kind,
    MarketHome, MicroBatch, Move, Ordered, OrderingCert, Round, Seat, Table, decode, encode,
    has_signed, id, signer_count, signers_well_formed,
};
use gothamdex_types::eip712::{
    Action, Cancel, CancelAll, Order, SetReferralSplit, SetReferrer, Withdraw, domain,
};
use gothamdex_types::header::{BatchHeader, HeaderError, SIGNING_TAG, TokenAmount, state_root};
use serde_json::Value;

const VECTORS: &str = include_str!("../vectors/batch.json");

fn vectors() -> Value {
    serde_json::from_str(VECTORS).unwrap()
}

fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key]
        .as_str()
        .unwrap_or_else(|| panic!("missing string field {key}"))
}

fn num<T: FromStr>(v: &Value, key: &str) -> T
where
    T::Err: core::fmt::Debug,
{
    text(v, key).parse().unwrap()
}

fn list<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v[key]
        .as_array()
        .unwrap_or_else(|| panic!("missing list {key}"))
}

fn bytes(v: &Value, key: &str) -> Vec<u8> {
    text(v, key).parse::<Bytes>().unwrap().to_vec()
}

fn addresses(v: &Value, key: &str) -> Vec<Address> {
    list(v, key)
        .iter()
        .map(|a| a.as_str().unwrap().parse().unwrap())
        .collect()
}

fn markets(v: &Value, key: &str) -> Vec<u32> {
    list(v, key)
        .iter()
        .map(|m| m.as_str().unwrap().parse().unwrap())
        .collect()
}

fn deployment(v: &Value) -> Deployment {
    Deployment {
        chain_id: num(&v["deployment"], "chainId"),
        inbox: num(&v["deployment"], "inbox"),
    }
}

fn action(v: &Value) -> Action {
    let m = &v["message"];
    match text(v, "kind") {
        "Order" => Action::Order(Order {
            account: num(m, "account"),
            signer: num(m, "signer"),
            market: num(m, "market"),
            isBuy: m["isBuy"].as_bool().unwrap(),
            price: num(m, "price"),
            qty: num(m, "qty"),
            flags: num(m, "flags"),
            nonce: num(m, "nonce"),
            epoch: num(m, "epoch"),
            deadline: num(m, "deadline"),
        }),
        "Cancel" => Action::Cancel(Cancel {
            account: num(m, "account"),
            signer: num(m, "signer"),
            nonce: num(m, "nonce"),
        }),
        "CancelAll" => Action::CancelAll(CancelAll {
            account: num(m, "account"),
            signer: num(m, "signer"),
            newEpoch: num(m, "newEpoch"),
            deadline: num(m, "deadline"),
        }),
        "Withdraw" => Action::Withdraw(Withdraw {
            account: num(m, "account"),
            signer: num(m, "signer"),
            token: num(m, "token"),
            amount: num(m, "amount"),
            to: num(m, "to"),
            nonce: num(m, "nonce"),
            deadline: num(m, "deadline"),
        }),
        "SetReferrer" => Action::SetReferrer(SetReferrer {
            account: num(m, "account"),
            signer: num(m, "signer"),
            referrer: num(m, "referrer"),
            nonce: num(m, "nonce"),
            deadline: num(m, "deadline"),
        }),
        "SetReferralSplit" => Action::SetReferralSplit(SetReferralSplit {
            account: num(m, "account"),
            signer: num(m, "signer"),
            referrerShareBps: num(m, "referrerShareBps"),
            nonce: num(m, "nonce"),
            deadline: num(m, "deadline"),
        }),
        other => panic!("unknown kind {other}"),
    }
}

fn signed_action(v: &Value) -> SignedAction {
    SignedAction {
        auth: AuthScheme::try_from(num::<u8>(v, "auth")).unwrap(),
        sig_scheme: SigScheme::try_from(num::<u8>(v, "sigScheme")).unwrap(),
        action: action(v),
        signature: num(v, "signature"),
    }
}

fn micro_batch(v: &Value) -> MicroBatch {
    MicroBatch {
        shard: num(v, "shard"),
        start: num(v, "start"),
        height: num(v, "height"),
        parent: num(v, "parent"),
        time_ms: num(v, "timeMs"),
        takes_over: v["takesOver"].as_bool().unwrap(),
        actions: list(v, "actions").iter().map(signed_action).collect(),
    }
}

fn ordered(v: &Value) -> Ordered {
    Ordered {
        shard: num(v, "shard"),
        start: num(v, "start"),
        height: num(v, "height"),
        micro_batch: num(v, "microBatch"),
    }
}

fn executed(v: &Value) -> Executed {
    Executed {
        shard: num(v, "shard"),
        start: num(v, "start"),
        height: num(v, "height"),
        micro_batch: num(v, "microBatch"),
        round: num(v, "round"),
        result_root: num(v, "resultRoot"),
        book_root: num(v, "bookRoot"),
    }
}

fn ordering_cert(v: &Value) -> OrderingCert {
    OrderingCert {
        ordered: ordered(&v["ordered"]),
        signers: bytes(v, "signers"),
        signature: num::<BlsSignature>(v, "signature"),
    }
}

fn fill_cert(v: &Value) -> FillCert {
    FillCert {
        executed: executed(&v["executed"]),
        signers: bytes(v, "signers"),
        signature: num::<BlsSignature>(v, "signature"),
    }
}

fn command(v: &Value) -> Command {
    match text(v, "kind") {
        "Split" => Command::Split {
            from: num(v, "from"),
            markets: markets(v, "markets"),
        },
        "Voters" => Command::Voters {
            shard: num(v, "shard"),
            voters: addresses(v, "voters"),
        },
        "Reset" => Command::Reset {
            shard: num(v, "shard"),
            voters: addresses(v, "voters"),
        },
        "SettlementVoters" => Command::SettlementVoters {
            voters: addresses(v, "voters"),
        },
        other => panic!("unknown command {other}"),
    }
}

fn round(v: &Value) -> Round {
    Round {
        number: num(v, "number"),
        parent: num(v, "parent"),
        time_ms: num(v, "timeMs"),
        reserve: list(v, "reserve").iter().map(ordering_cert).collect(),
        settle: list(v, "settle").iter().map(fill_cert).collect(),
        command: (!v["command"].is_null()).then(|| command(&v["command"])),
        table: num(v, "table"),
    }
}

fn seat(v: &Value) -> Seat {
    Seat {
        from: num(v, "from"),
        start: num(v, "start"),
        voters: addresses(v, "voters"),
    }
}

fn table(v: &Value) -> Table {
    Table {
        version: num(v, "version"),
        settlement: list(v, "settlement").iter().map(seat).collect(),
        shards: list(v, "shards")
            .iter()
            .map(|seats| seats.as_array().unwrap().iter().map(seat).collect())
            .collect(),
        markets: list(v, "markets")
            .iter()
            .map(|h| MarketHome {
                market: num(h, "market"),
                shard: num(h, "shard"),
            })
            .collect(),
        moving: (!v["moving"].is_null()).then(|| {
            let m = &v["moving"];
            Move {
                markets: markets(m, "markets"),
                from: num(m, "from"),
                to: num(m, "to"),
                gone_from: num(m, "goneFrom"),
            }
        }),
    }
}

fn header(v: &Value) -> BatchHeader {
    BatchHeader {
        batchId: num(v, "batchId"),
        epoch: num(v, "epoch"),
        engineVersion: num(v, "engineVersion"),
        round: num(v, "round"),
        prevStateRoot: num(v, "prevStateRoot"),
        stateRoot: num(v, "stateRoot"),
        accountsRoot: num(v, "accountsRoot"),
        shardRoots: list(v, "shardRoots")
            .iter()
            .map(|r| r.as_str().unwrap().parse().unwrap())
            .collect(),
        dataRoot: num(v, "dataRoot"),
        eventsRoot: num(v, "eventsRoot"),
        withdrawalsRoot: num(v, "withdrawalsRoot"),
        pricesRoot: num(v, "pricesRoot"),
        depositCount: num(v, "depositCount"),
        depositQueueHash: num(v, "depositQueueHash"),
        forcedCount: num(v, "forcedCount"),
        forcedQueueHash: num(v, "forcedQueueHash"),
        totalLiabilities: list(v, "totalLiabilities")
            .iter()
            .map(|l| TokenAmount {
                token: num(l, "token"),
                amount: num(l, "amount"),
            })
            .collect(),
    }
}

/// The value encodes to the bytes of the vector, the bytes decode to the
/// value, and no changed byte gives another accepted form of the same value.
fn check_bytes<T>(vector: &Value, value: &T)
where
    T: BorshSerialize + BorshDeserialize + PartialEq + core::fmt::Debug,
{
    let name = text(vector, "name");
    let expected = bytes(vector, "encoded");
    assert_eq!(encode(value).unwrap(), expected, "{name}: bytes");
    assert_eq!(&decode::<T>(&expected).unwrap(), value, "{name}: decode");

    // One byte more, or one less, is not accepted.
    let mut longer = expected.clone();
    longer.push(0);
    assert_eq!(
        decode::<T>(&longer),
        Err(DecodeError),
        "{name}: one byte more"
    );
    assert_eq!(
        decode::<T>(&expected[..expected.len() - 1]),
        Err(DecodeError),
        "{name}: one byte less"
    );

    // Change one byte at a time: the result either does not decode or is a
    // different value that encodes back to exactly the changed bytes. This
    // samples the rule that a value has one byte form; it does not prove it.
    for at in 0..expected.len() {
        for flip in [0x01, 0x80, 0xff] {
            let mut changed = expected.clone();
            changed[at] ^= flip;
            if let Ok(other) = decode::<T>(&changed) {
                assert_ne!(&other, value, "{name}: byte {at} does not matter");
                assert_eq!(encode(&other).unwrap(), changed, "{name}: byte {at}");
            }
        }
    }
}

fn check_id<T: BorshSerialize>(all: &Value, vector: &Value, kind: Kind, value: &T) {
    let expected: B256 = num(vector, "id");
    let here = deployment(all);
    assert_eq!(
        id(&here, kind, value).unwrap(),
        expected,
        "{}",
        text(vector, "name")
    );

    // Another chain, another contract or another kind gives another id.
    let other_chain = Deployment {
        chain_id: 1,
        ..here
    };
    let other_inbox = Deployment {
        inbox: Address::repeat_byte(0x11),
        ..here
    };
    assert_ne!(id(&other_chain, kind, value).unwrap(), expected);
    assert_ne!(id(&other_inbox, kind, value).unwrap(), expected);
    for other in [
        Kind::MicroBatch,
        Kind::Ordered,
        Kind::Executed,
        Kind::Round,
        Kind::Table,
    ] {
        if other != kind {
            assert_ne!(id(&here, other, value).unwrap(), expected);
        }
    }
}

#[test]
fn the_vectors_are_of_this_format_version() {
    let all = vectors();
    assert_eq!(num::<u32>(&all, "formatVersion"), FORMAT_VERSION);
    assert_eq!(text(&all, "headerSigningTag"), SIGNING_TAG);
    assert_eq!(
        SIGNING_TAG,
        format!("GothamDEX BatchHeader v{FORMAT_VERSION}")
    );
}

#[test]
fn micro_batches_match_the_vectors() {
    let all = vectors();
    let user_domain = domain(
        num(&all["userDomain"], "chainId"),
        num(&all["userDomain"], "verifyingContract"),
    );
    let mut kinds_seen = [false; 6];
    for vector in list(&all, "microBatches") {
        let value = micro_batch(&vector["value"]);
        check_bytes(vector, &value);
        check_id(&all, vector, Kind::MicroBatch, &value);
        assert_eq!(
            value.id(&deployment(&all)).unwrap(),
            num::<B256>(vector, "id")
        );
        assert_eq!(value.check_form(), Ok(()));
        // The messages are real: each is signed by the account it names.
        for signed in &value.actions {
            assert_eq!(verify(&user_domain, signed), Ok(signed.action.account()));
            // auth, signature scheme, then the kind.
            kinds_seen[usize::from(encode(signed).unwrap()[2])] = true;
        }
    }
    assert_eq!(
        kinds_seen, [true; 6],
        "one message of every kind is covered"
    );
}

#[test]
fn a_micro_batch_names_the_kind_of_each_message_by_its_number() {
    let all = vectors();
    let first = micro_batch(&list(&all, "microBatches")[0]["value"]);
    let kinds: Vec<u8> = first
        .actions
        .iter()
        // auth, signature scheme, then the kind.
        .map(|signed| encode(signed).unwrap()[2])
        .collect();
    assert_eq!(kinds, [0, 0, 1, 2, 3, 4, 5]);
}

#[test]
fn certificates_match_the_vectors() {
    let all = vectors();
    for vector in list(&all, "ordered") {
        let value = ordered(&vector["value"]);
        check_bytes(vector, &value);
        check_id(&all, vector, Kind::Ordered, &value);
        assert_eq!(
            value.id(&deployment(&all)).unwrap(),
            num::<B256>(vector, "id")
        );
    }
    for vector in list(&all, "executed") {
        let value = executed(&vector["value"]);
        check_bytes(vector, &value);
        check_id(&all, vector, Kind::Executed, &value);
        assert_eq!(
            value.id(&deployment(&all)).unwrap(),
            num::<B256>(vector, "id")
        );
    }
    for vector in list(&all, "orderingCerts") {
        check_bytes(vector, &ordering_cert(&vector["value"]));
    }
    for vector in list(&all, "fillCerts") {
        check_bytes(vector, &fill_cert(&vector["value"]));
    }
}

#[test]
fn commands_tables_and_rounds_match_the_vectors() {
    let all = vectors();
    for vector in list(&all, "commands") {
        let value = command(&vector["value"]);
        check_bytes(vector, &value);
        assert_eq!(value.check_form(), Ok(()));
    }
    for vector in list(&all, "tables") {
        let value = table(&vector["value"]);
        check_bytes(vector, &value);
        check_id(&all, vector, Kind::Table, &value);
        assert_eq!(
            value.id(&deployment(&all)).unwrap(),
            num::<B256>(vector, "id")
        );
        assert_eq!(value.check_form(), Ok(()));
    }
    for vector in list(&all, "rounds") {
        let value = round(&vector["value"]);
        check_bytes(vector, &value);
        check_id(&all, vector, Kind::Round, &value);
        assert_eq!(
            value.id(&deployment(&all)).unwrap(),
            num::<B256>(vector, "id")
        );
        assert_eq!(value.check_form(), Ok(()));
    }
}

#[test]
fn the_vectors_hang_together() {
    let all = vectors();
    let batches = list(&all, "microBatches");
    let first_id: B256 = num(&batches[0], "id");
    assert_eq!(micro_batch(&batches[1]["value"]).parent, first_id);
    assert_eq!(micro_batch(&batches[2]["value"]).parent, first_id);
    assert_eq!(
        ordered(&list(&all, "ordered")[0]["value"]).micro_batch,
        first_id
    );

    let rounds = list(&all, "rounds");
    let tables = list(&all, "tables");
    assert_eq!(
        round(&rounds[1]["value"]).parent,
        num::<B256>(&rounds[0], "id")
    );
    assert_eq!(
        round(&rounds[0]["value"]).table,
        num::<B256>(&tables[0], "id")
    );
    assert_eq!(
        round(&rounds[1]["value"]).table,
        num::<B256>(&tables[1], "id")
    );
}

#[test]
fn bytes_the_encoder_would_not_write_are_rejected() {
    let all = vectors();
    let vector = &list(&all, "microBatches")[1];
    let good = bytes(vector, "encoded");
    assert!(decode::<MicroBatch>(&good).is_ok());

    // shard (2) + start (4) + height (8) + parent (32) + time (8), then the flag.
    let flag_at = 54;
    assert_eq!(good[flag_at], 0);
    let mut bad_flag = good.clone();
    bad_flag[flag_at] = 2;
    assert_eq!(decode::<MicroBatch>(&bad_flag), Err(DecodeError));

    // A list that claims more items than there are bytes.
    let mut long_list = good.clone();
    long_list[flag_at + 1] = 1;
    assert_eq!(decode::<MicroBatch>(&long_list), Err(DecodeError));

    // Unknown kinds of message, scheme and command.
    let first = micro_batch(&list(&all, "microBatches")[0]["value"]);
    let signed = encode(&first.actions[0]).unwrap();
    for (at, tag) in [(0, 2), (1, 1), (2, 6)] {
        let mut unknown = signed.clone();
        unknown[at] = tag;
        assert_eq!(
            decode::<SignedAction>(&unknown),
            Err(DecodeError),
            "tag {at}"
        );
    }
    let split = bytes(&list(&all, "commands")[0], "encoded");
    let mut unknown = split.clone();
    unknown[0] = 4;
    assert_eq!(decode::<Command>(&unknown), Err(DecodeError));

    // An option is 0 or 1, nothing else.
    let table_bytes = bytes(&list(&all, "tables")[0], "encoded");
    let mut bad_option = table_bytes.clone();
    *bad_option.last_mut().unwrap() = 2;
    assert_eq!(decode::<Table>(&bad_option), Err(DecodeError));
}

#[test]
fn a_chain_starts_at_one_without_a_parent() {
    let all = vectors();
    let first = micro_batch(&list(&all, "microBatches")[0]["value"]);
    let second = micro_batch(&list(&all, "microBatches")[1]["value"]);

    let zero = MicroBatch {
        height: 0,
        ..first.clone()
    };
    assert_eq!(zero.check_form(), Err(FormError::Zero));
    let first_with_parent = MicroBatch {
        parent: second.parent,
        ..first
    };
    assert_eq!(first_with_parent.check_form(), Err(FormError::Parent));
    let orphan = MicroBatch {
        parent: B256::ZERO,
        ..second
    };
    assert_eq!(orphan.check_form(), Err(FormError::Parent));

    let round_two = round(&list(&all, "rounds")[1]["value"]);
    let zero = Round {
        number: 0,
        ..round_two.clone()
    };
    assert_eq!(zero.check_form(), Err(FormError::Zero));
    let orphan = Round {
        parent: B256::ZERO,
        ..round_two
    };
    assert_eq!(orphan.check_form(), Err(FormError::Parent));
}

#[test]
fn a_round_names_a_shard_once_and_in_order() {
    let all = vectors();
    let good = round(&list(&all, "rounds")[1]["value"]);
    assert_eq!(good.settle.len(), 2);

    let mut swapped = good.clone();
    swapped.settle.reverse();
    assert_eq!(swapped.check_form(), Err(FormError::Order));

    let mut twice = good.clone();
    twice.settle[1].executed.shard = twice.settle[0].executed.shard;
    assert_eq!(twice.check_form(), Err(FormError::Order));

    let cert = ordering_cert(&list(&all, "orderingCerts")[0]["value"]);
    let mut reserved_twice = good.clone();
    reserved_twice.reserve = vec![cert.clone(), cert];
    assert_eq!(reserved_twice.check_form(), Err(FormError::Order));

    let mut bad_command = good;
    bad_command.command = Some(Command::Split {
        from: 0,
        markets: vec![3, 2],
    });
    assert_eq!(bad_command.check_form(), Err(FormError::Order));
}

#[test]
fn a_command_has_one_form() {
    let voter = Address::repeat_byte(1);
    let other = Address::repeat_byte(2);
    let split = |markets: Vec<u32>| Command::Split { from: 0, markets };
    assert_eq!(split(vec![]).check_form(), Err(FormError::Empty));
    assert_eq!(split(vec![2, 2]).check_form(), Err(FormError::Order));
    assert_eq!(split(vec![2, 5]).check_form(), Ok(()));

    for make in [
        |voters| Command::Voters { shard: 1, voters },
        |voters| Command::Reset { shard: 1, voters },
        |voters| Command::SettlementVoters { voters },
    ] {
        assert_eq!(make(vec![]).check_form(), Err(FormError::Empty));
        assert_eq!(
            make(vec![voter, other, voter]).check_form(),
            Err(FormError::Duplicate)
        );
        // The order of voters is free: it fixes their bits in a certificate.
        assert_eq!(make(vec![other, voter]).check_form(), Ok(()));
    }
}

#[test]
fn a_table_has_one_form() {
    let all = vectors();
    let good = table(&list(&all, "tables")[1]["value"]);
    assert_eq!(good.check_form(), Ok(()));
    let broken = |change: fn(&mut Table)| {
        let mut table = good.clone();
        change(&mut table);
        table.check_form()
    };

    assert_eq!(broken(|t| t.settlement.clear()), Err(FormError::Empty));
    assert_eq!(broken(|t| t.shards.clear()), Err(FormError::Empty));
    assert_eq!(broken(|t| t.shards[1].clear()), Err(FormError::Empty));
    assert_eq!(broken(|t| t.shards[0].reverse()), Err(FormError::Order));
    assert_eq!(broken(|t| t.shards[0][1].from = 1), Err(FormError::Order));
    assert_eq!(
        broken(|t| t.shards[0][0].voters.clear()),
        Err(FormError::Empty)
    );
    assert_eq!(
        broken(|t| t.shards[0][0].voters[1] = t.shards[0][0].voters[0]),
        Err(FormError::Duplicate)
    );
    assert_eq!(broken(|t| t.settlement[0].start = 1), Err(FormError::Start));
    assert_eq!(broken(|t| t.shards[0][0].start = 2), Err(FormError::Start));
    assert_eq!(broken(|t| t.markets.swap(0, 1)), Err(FormError::Order));
    assert_eq!(broken(|t| t.markets[1].market = 1), Err(FormError::Order));
    assert_eq!(
        broken(|t| t.markets[0].shard = 2),
        Err(FormError::UnknownShard)
    );

    let moving = |change: fn(&mut Move)| {
        let mut table = good.clone();
        change(table.moving.as_mut().unwrap());
        table.check_form()
    };
    assert_eq!(moving(|m| m.markets.clear()), Err(FormError::Empty));
    assert_eq!(moving(|m| m.markets.reverse()), Err(FormError::Order));
    assert_eq!(moving(|m| m.to = 2), Err(FormError::UnknownShard));
    assert_eq!(moving(|m| m.from = 7), Err(FormError::UnknownShard));
    assert_eq!(moving(|m| m.from = 1), Err(FormError::Move));
    assert_eq!(moving(|m| m.gone_from = 0), Err(FormError::Move));
    // Market 1 stays in shard 0, and market 9 is not listed at all.
    assert_eq!(moving(|m| m.markets = vec![1, 2]), Err(FormError::Move));
    assert_eq!(moving(|m| m.markets = vec![2, 9]), Err(FormError::Move));
}

#[test]
fn a_table_has_no_more_shards_than_a_number_can_name() {
    let all = vectors();
    let mut table = table(&list(&all, "tables")[0]["value"]);
    let seats = table.shards[0].clone();
    table.shards = vec![seats.clone(); 65_536];
    assert_eq!(table.check_form(), Ok(()));
    table.shards.push(seats);
    assert_eq!(table.check_form(), Err(FormError::TooManyShards));
}

/// After a reset a shard decides a height again. What was signed for the
/// dropped micro-batch must not stand for the new one.
#[test]
fn a_reset_gives_other_ids_at_the_same_height() {
    let all = vectors();
    let here = deployment(&all);
    let batches = list(&all, "microBatches");
    let dropped = micro_batch(&batches[1]["value"]);
    let again = micro_batch(&batches[2]["value"]);
    assert_eq!((dropped.shard, dropped.height), (again.shard, again.height));
    assert_eq!(dropped.parent, again.parent);
    assert_eq!((dropped.start, again.start), (0, 1));
    assert_ne!(dropped.id(&here).unwrap(), again.id(&here).unwrap());

    // The statements name the count themselves: with the same micro-batch
    // id, another count is another statement.
    let ordered = ordered(&list(&all, "ordered")[0]["value"]);
    let later = Ordered {
        start: 1,
        ..ordered
    };
    assert_ne!(ordered.id(&here).unwrap(), later.id(&here).unwrap());
    let executed = executed(&list(&all, "executed")[0]["value"]);
    let later = Executed {
        start: 1,
        ..executed
    };
    assert_ne!(executed.id(&here).unwrap(), later.id(&here).unwrap());
    // And a result under another reservation is another statement.
    let reserved_again = Executed {
        round: executed.round + 1,
        ..executed
    };
    assert_ne!(
        executed.id(&here).unwrap(),
        reserved_again.id(&here).unwrap()
    );
}

#[test]
fn signers_have_one_form() {
    // 4 voters: one byte, the upper four bits unused.
    assert!(signers_well_formed(&[0b0000_0111], 4));
    assert!(!signers_well_formed(&[0b0001_0111], 4));
    assert!(!signers_well_formed(&[0b0000_0111, 0], 4));
    assert!(!signers_well_formed(&[], 4));
    // 16 voters: two full bytes.
    assert!(signers_well_formed(&[0xff, 0xff], 16));
    assert!(!signers_well_formed(&[0xff], 16));
    // 17 voters: one bit of a third byte.
    assert!(signers_well_formed(&[0, 0, 1], 17));
    assert!(!signers_well_formed(&[0, 0, 2], 17));
    assert!(signers_well_formed(&[], 0));

    let all = vectors();
    let cert = fill_cert(&list(&all, "fillCerts")[1]["value"]);
    assert!(signers_well_formed(&cert.signers, 16));
    assert_eq!(signer_count(&cert.signers), 11);
    let signed: Vec<usize> = (0..20).filter(|i| has_signed(&cert.signers, *i)).collect();
    assert_eq!(signed, [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
}

#[test]
fn headers_match_the_vectors() {
    let all = vectors();
    let here = deployment(&all);
    for vector in list(&all, "headers") {
        let name = text(vector, "name");
        let value = header(&vector["header"]);
        let expected = bytes(vector, "encoded");
        assert_eq!(value.abi_encode(), expected, "{name}: bytes");
        assert_eq!(
            BatchHeader::abi_decode(&expected).unwrap(),
            value,
            "{name}: decode"
        );
        assert_eq!(value.hash(), num::<B256>(vector, "hash"), "{name}: hash");
        assert_eq!(
            value.hash(),
            keccak256(&expected),
            "{name}: hash of the bytes"
        );
        assert_eq!(
            value.signing_digest(here.chain_id, here.inbox),
            num::<B256>(vector, "signingDigest"),
            "{name}: signing digest"
        );
        assert_eq!(value.check_form(), Ok(()), "{name}: form");

        // Another chain or contract gives another digest for the same header.
        assert_ne!(
            value.signing_digest(1, here.inbox),
            value.signing_digest(here.chain_id, here.inbox)
        );
        assert_ne!(
            value.signing_digest(here.chain_id, Address::repeat_byte(0x11)),
            value.signing_digest(here.chain_id, here.inbox)
        );
        assert_ne!(
            value.signing_digest(here.chain_id, here.inbox),
            value.hash()
        );
    }
}

#[test]
fn every_field_of_a_header_changes_its_hash() {
    let all = vectors();
    let good = header(&list(&all, "headers")[1]["header"]);
    let other = B256::repeat_byte(0x5a);
    let changes: [fn(&mut BatchHeader, B256); 17] = [
        |h, _| h.batchId -= 1,
        |h, _| h.epoch += 1,
        |h, _| h.engineVersion -= 1,
        |h, _| h.round += 1,
        |h, o| h.prevStateRoot = o,
        |h, o| h.stateRoot = o,
        |h, o| h.accountsRoot = o,
        |h, o| h.shardRoots[2] = o,
        |h, o| h.dataRoot = o,
        |h, o| h.eventsRoot = o,
        |h, o| h.withdrawalsRoot = o,
        |h, o| h.pricesRoot = o,
        |h, _| h.depositCount += 1,
        |h, o| h.depositQueueHash = o,
        |h, _| h.forcedCount += 1,
        |h, o| h.forcedQueueHash = o,
        |h, _| h.totalLiabilities[0].amount += 1,
    ];
    let mut seen = vec![good.hash()];
    for change in changes {
        let mut changed = header(&list(&all, "headers")[1]["header"]);
        change(&mut changed, other);
        assert!(!seen.contains(&changed.hash()));
        seen.push(changed.hash());
    }
    // Lists: one root less, one token less, two roots swapped.
    let mut shorter = header(&list(&all, "headers")[1]["header"]);
    shorter.shardRoots.pop();
    assert!(!seen.contains(&shorter.hash()));
    let mut fewer = header(&list(&all, "headers")[1]["header"]);
    fewer.totalLiabilities.pop();
    assert!(!seen.contains(&fewer.hash()));
    let mut swapped = header(&list(&all, "headers")[1]["header"]);
    swapped.shardRoots.swap(0, 1);
    assert!(!seen.contains(&swapped.hash()));
}

#[test]
fn a_header_has_one_form() {
    let all = vectors();
    let good = header(&list(&all, "headers")[1]["header"]);
    assert_eq!(
        good.stateRoot,
        state_root(good.accountsRoot, &good.shardRoots)
    );
    let broken = |change: fn(&mut BatchHeader)| {
        let mut changed = header(&list(&all, "headers")[1]["header"]);
        change(&mut changed);
        changed.check_form()
    };
    assert_eq!(
        broken(|h| h.accountsRoot = B256::ZERO),
        Err(HeaderError::StateRoot)
    );
    assert_eq!(
        broken(|h| h.shardRoots.swap(0, 1)),
        Err(HeaderError::StateRoot)
    );
    assert_eq!(
        broken(|h| {
            h.shardRoots.pop();
        }),
        Err(HeaderError::StateRoot)
    );
    assert_eq!(broken(|h| h.shardRoots.clear()), Err(HeaderError::NoShard));
    // The number of shards is hashed: a root moved from the list into the
    // accounts root, or a list cut short, gives another state root.
    let roots = &good.shardRoots;
    assert_ne!(
        state_root(good.accountsRoot, roots),
        state_root(good.accountsRoot, &roots[..2])
    );
    assert_ne!(
        state_root(good.accountsRoot, &roots[..1]),
        keccak256([good.accountsRoot.as_slice(), roots[0].as_slice()].concat()),
        "not the hash of two hashes side by side"
    );
    assert_eq!(
        broken(|h| h.totalLiabilities.swap(0, 1)),
        Err(HeaderError::LiabilitiesOrder)
    );
    assert_eq!(
        broken(|h| h.totalLiabilities[1].token = h.totalLiabilities[0].token),
        Err(HeaderError::LiabilitiesOrder)
    );
    assert_eq!(
        broken(|h| h.totalLiabilities[0].amount = 0),
        Err(HeaderError::ZeroLiability)
    );
    // The largest amount a token can have fits.
    assert_eq!(good.totalLiabilities[1].amount, u128::MAX);
    assert_eq!(
        U256::from(good.totalLiabilities[1].amount),
        U256::from(u128::MAX)
    );
}
