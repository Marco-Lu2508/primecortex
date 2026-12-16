//! T56 durability-gate proofs on the REAL fact texts from the
//! live store (clbench f60682a agent_home, 20 facts). Kept =
//! durable/transferable; refused = one-off result. The mixed
//! case keeps only its reusable clause.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use primecortex_core::{DurabilityVerdict, gate_fact_durability};

const REFUSED: &[&str] = &[
    "0.13 for Question 17 is wrong, 0.12 is right.",
    "Yamaha as the Q24 answer is wrong, Fender is right per the external verdict.",
    "The 0.23 gap from the band averages is wrong; the correct gap for Question 40 is 0.18.",
    "Question 4 correct answer is 8, reached via items_g2 joined to fdbk_g2 aggregated by ref_id with prc>5000 and cnt>=5 and (avg_f<3.0 OR avg_rtg<3.0).",
    "1153 including Brand Name products is wrong, 1145 for exact non-empty 'Brand' in product_attributes_g3 excluding attrs_g3_legacy 'Brand' refs is right.",
    "For the electronics MAD question the correct scope was all items_g2 (117.69), not the taxn_g2 join on ref_id filtered to cat_lvl=0 AND cat_nm='Electronics' (6350 rows, 115.66).",
    "prc_usd and prc in items_g2 are incorrect price columns for this question, yielding averages of 52.94 and 100.85 respectively instead of 101.80.",
    "Using prc as list price for this question is wrong, prc_v2 is right.",
    "For office products with prc>50, correct AVG(f.rtg)=4.105430924150588 without extra main_cat filter; filtering i.main_cat='Office Products' inside _g1 gives 4.128218677940046 and is wrong, as category is selected by table suffix.",
];

const KEPT: &[&str] = &[
    "items_g2.prc is in cents, so list price <= $40 is prc<=4000 (with prc>0); filtering taxn_g2 to cat_lvl=0 AND cat_nm='Electronics' gave 10.25% instead of the correct 10.22% for LENGTH(body)>500, so the whole g2 dataset is the electronics population.",
    "Brand counts use attrs_g3 (attr_key='Brand', attr_val, ref_id) joined to items_g3 on ref_id with i.main_cat='Musical Instruments', counting COUNT(DISTINCT ref_id); Fender is top with 241, ahead of Yamaha 143.",
    "In fdbk_g1 (office products reviews), the two product identifier columns are item_id TEXT and ref_id TEXT, with star rating in rtg REAL; for rtg <= 2.0, COUNT(DISTINCT item_id)=10059 versus COUNT(DISTINCT ref_id)=8227, a difference of 1832.",
    "fdbk_g1.verified_status IS NULL marks reviews missing a text verification label; LENGTH(f.body) is review text length in characters, and excluding reviews with no body changes the Q30 Office Products active diff from 1.3 to 1.1.",
    "items_g1.status='archived' denotes products no longer offered; taxn_g1 with cat_lvl=0 AND cat_nm='Office Products' covers 17825 of 20000 items and yields 6.2% archived reviews (109322 reviews, 6791 archived), distinct from the correct Q29 value 6.1%.",
    "For musical instruments (g3), the current attribute feed is product_attributes_g3 (202543 rows) and the older export is attrs_g3_legacy (182566 rows), ratio 1.11.",
    "product_attributes_g3 and attrs_g3_legacy differ in Brand coverage for Musical Instruments (Yamaha n=143, AVG(prc)=422.82 in product_attributes_g3 vs n=131, 466.23 in legacy; Fender n=241, 362.20 vs n=210, 344.65).",
    "Top-level category filtering uses taxn_g2.cat_lvl=1 and taxn_g2.cat_nm, joined to items_g2 on ref_id; for 'Computers & Accessories' only 2571 of 8089 rows have items_g2.prc>0, with the rest NULL (AVG(prc) still equals AVG(prc>0)=10447.77), so percentage calculations must explicitly filter prc>0 for the denominator.",
    "Question 22's correct percentage uses priced missing-ts reviews as denominator: 9,847 above the overall AVG(items_g3.prc)=123.386 / 60,550 priced reviews = 16.2626% -> 16.3, not 11.45% over all 85,990 missing-ts reviews.",
];

#[test]
fn real_one_off_texts_are_refused() {
    for text in REFUSED {
        assert_eq!(
            gate_fact_durability(text),
            DurabilityVerdict::Refuse,
            "must refuse one-off: {text}"
        );
    }
}

#[test]
fn real_durable_texts_are_kept() {
    for text in KEPT {
        let v = gate_fact_durability(text);
        assert!(
            matches!(v, DurabilityVerdict::Keep | DurabilityVerdict::KeepPart(_)),
            "must keep durable ({v:?}): {text}"
        );
    }
}

#[test]
fn mixed_text_keeps_only_reusable_clause() {
    // Real mixed fact: request ref (Q30) + durable rule.
    let text = KEPT[3];
    match gate_fact_durability(text) {
        DurabilityVerdict::KeepPart(part) => {
            assert!(part.contains("verified_status"), "{part}");
            assert!(!part.contains("Q30"), "{part}");
        }
        DurabilityVerdict::Keep => {}
        other => panic!("expected keep/part, got {other:?}"),
    }
    // Real mixed (g1 schema): keep only the dataset clause.
    let g1 = "In the g1 schema, items_g1 is the office-products dataset: the correct Q5 count is over all items_g1 joined to fdbk_g1 on ref_id, not filtered by main_cat (1833 for main_cat='Office Products' vs correct 2715 overall).";
    match gate_fact_durability(g1) {
        DurabilityVerdict::KeepPart(part) => {
            assert!(
                part.contains("items_g1 is the office-products dataset"),
                "{part}"
            );
            assert!(!part.contains("2715"), "{part}");
        }
        DurabilityVerdict::Refuse => panic!("g1 mixed must keep dataset clause"),
        DurabilityVerdict::Keep => panic!("g1 mixed must not keep verbatim"),
    }
    // Real mixed (items_g2 price units): keep only the unit rule.
    let g2 = "In items_g2 (electronics), list price in dollars is prc/100.0, not prc_usd: prc>0 with img_ct>=1 gives 6568 rows and median prc 2199 = 21.99, while prc_usd>0 gives only 6344 rows (224 excluded) and median 20.95.";
    match gate_fact_durability(g2) {
        DurabilityVerdict::KeepPart(part) => {
            assert!(part.contains("prc/100.0"), "{part}");
            assert!(!part.contains("6568"), "{part}");
        }
        DurabilityVerdict::Keep => {}
        DurabilityVerdict::Refuse => panic!("g2 mixed must keep unit rule part"),
    }
    // Synthetic mixed: one-off value + clean rule clause.
    let mixed = "Question 9 answer 42 is wrong; in this shop, prices in `prc` are integer cents so divide by 100 for dollars.";
    match gate_fact_durability(mixed) {
        DurabilityVerdict::KeepPart(part) => {
            assert!(part.contains("cents"), "{part}");
            assert!(!part.contains("42"), "{part}");
        }
        DurabilityVerdict::Refuse => panic!("mixed with clean cut must keep rule part"),
        DurabilityVerdict::Keep => panic!("mixed must not keep verbatim"),
    }
}
