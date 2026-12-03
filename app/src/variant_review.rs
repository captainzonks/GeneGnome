// ==============================================================================
// variant_review.rs - User Calls at the Variant Review Positions
// ==============================================================================
// Description: Looks up the user's genotype at the positions shown on the
//              variant review page, from the 23andMe file first and the
//              imputed VCF second. Independent of the reference panel.
// Author: Matt Barham
// Created: 2026-12-03
// Modified: 2026-12-03
// Version: 1.0.0
// ==============================================================================

use crate::merge::user_sample;
use crate::models::{DataSource, ReferencePanelVariant};
use crate::parsers::genome23andme::Genome23Record;
use crate::parsers::vcf::VCFRecord;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// A position shown on the review page: GRCh37, forward strand
pub struct ReviewVariant {
    pub rsid: &'static str,
    pub chromosome: u8,
    pub position: u64,
    pub ref_allele: &'static str,
    pub alt_allele: &'static str,
}

const fn site(
    rsid: &'static str,
    chromosome: u8,
    position: u64,
    ref_allele: &'static str,
    alt_allele: &'static str,
) -> ReviewVariant {
    ReviewVariant {
        rsid,
        chromosome,
        position,
        ref_allele,
        alt_allele,
    }
}

/// Must list the same variants as `frontend/www/data/variant_cards.json`
pub const REVIEW_VARIANTS: [ReviewVariant; 17] = [
    site("rs4988235", 2, 136_608_646, "G", "A"),
    site("rs671", 12, 112_241_766, "G", "A"),
    site("rs1815739", 11, 66_328_095, "T", "C"),
    site("rs12913832", 15, 28_365_618, "A", "G"),
    site("rs713598", 7, 141_673_345, "C", "G"),
    site("rs1726866", 7, 141_672_705, "G", "A"),
    site("rs10246939", 7, 141_672_604, "T", "C"),
    site("rs17822931", 16, 48_258_198, "C", "T"),
    site("rs1805007", 16, 89_986_117, "C", "T"),
    site("rs1805008", 16, 89_986_144, "C", "T"),
    site("rs1805009", 16, 89_986_546, "G", "C"),
    site("rs429358", 19, 45_411_941, "T", "C"),
    site("rs7412", 19, 45_412_079, "C", "T"),
    site("rs1800562", 6, 26_093_141, "G", "A"),
    site("rs1799945", 6, 26_091_179, "C", "G"),
    site("rs6025", 1, 169_519_049, "T", "C"),
    site("rs7903146", 10, 114_758_349, "C", "T"),
];

/// The user's call at one review variant
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VariantCall {
    pub rsid: String,
    /// Two forward-strand alleles, REF first when heterozygous. None if the
    /// user's files hold no usable call.
    pub alleles: Option<String>,
    pub source: DataSource,
    /// Imputation R² for imputed calls
    pub imputation_quality: Option<f64>,
}

/// Look up every review variant in the user's files, with the same precedence
/// and thresholds as the merge
pub fn review_calls(
    genome: &[Genome23Record],
    imputed: &HashMap<u8, Vec<VCFRecord>>,
) -> Vec<VariantCall> {
    REVIEW_VARIANTS
        .iter()
        .map(|variant| review_call(variant, genome, imputed))
        .collect()
}

fn review_call(
    variant: &ReviewVariant,
    genome: &[Genome23Record],
    imputed: &HashMap<u8, Vec<VCFRecord>>,
) -> VariantCall {
    let chromosome = variant.chromosome.to_string();
    let genotyped: Vec<_> = genome
        .iter()
        .filter(|r| r.position == variant.position && r.chromosome == chromosome)
        .collect();
    let record = imputed.get(&variant.chromosome).and_then(|records| {
        records.iter().find(|r| {
            r.position == variant.position
                && r.ref_allele == variant.ref_allele
                && r.alt_allele == variant.alt_allele
        })
    });
    let sample = user_sample(&as_reference(variant), &genotyped, record);

    VariantCall {
        rsid: variant.rsid.to_string(),
        alleles: sample.dosage.map(|_| alleles(variant, &sample.genotype)),
        source: sample.source,
        imputation_quality: sample.imputation_quality,
    }
}

/// The site in the shape the merge expects, with no panel samples
fn as_reference(variant: &ReviewVariant) -> ReferencePanelVariant {
    ReferencePanelVariant {
        chromosome: variant.chromosome,
        position: variant.position,
        rsid: Some(variant.rsid.to_string()),
        ref_allele: variant.ref_allele.to_string(),
        alt_allele: variant.alt_allele.to_string(),
        phased: false,
        allele_freq: None,
        minor_allele_freq: None,
        imputation_quality: None,
        is_typed: false,
        sample_genotypes: Vec::new(),
    }
}

/// Letters for a merged genotype such as `0|1`
fn alleles(variant: &ReviewVariant, genotype: &str) -> String {
    genotype
        .split('|')
        .map(|index| match index {
            "1" => variant.alt_allele,
            _ => variant.ref_allele,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(chromosome: &str, position: u64, genotype: &str) -> Genome23Record {
        Genome23Record {
            rsid: "x".into(),
            chromosome: chromosome.into(),
            position,
            genotype: genotype.into(),
        }
    }

    fn vcf(
        chromosome: u8,
        position: u64,
        alleles: (&str, &str),
        dosage: f64,
        r2: f64,
    ) -> (u8, Vec<VCFRecord>) {
        let record = VCFRecord {
            rsid: "x".into(),
            chromosome,
            position,
            ref_allele: alleles.0.into(),
            alt_allele: alleles.1.into(),
            dosage,
            imputation_quality: Some(r2),
        };
        (chromosome, vec![record])
    }

    fn call_for(calls: &[VariantCall], rsid: &str) -> VariantCall {
        calls.iter().find(|c| c.rsid == rsid).unwrap().clone()
    }

    #[test]
    fn reports_every_review_variant_once_even_without_data() {
        let calls = review_calls(&[], &HashMap::new());
        assert_eq!(calls.len(), REVIEW_VARIANTS.len());
        assert!(calls.iter().all(|c| c.alleles.is_none()));
        assert!(calls.iter().all(|c| c.source == DataSource::Missing));
    }

    #[test]
    fn a_raw_call_wins_and_heterozygotes_list_ref_first() {
        let genome = [raw("2", 136_608_646, "AG")];
        let imputed = HashMap::from([vcf(2, 136_608_646, ("G", "A"), 2.0, 0.9)]);
        let call = call_for(&review_calls(&genome, &imputed), "rs4988235");
        assert_eq!(call.alleles.as_deref(), Some("GA"));
        assert_eq!(call.source, DataSource::Genotyped);
        assert_eq!(call.imputation_quality, None);
    }

    #[test]
    fn an_imputed_record_fills_a_missing_or_unusable_raw_call() {
        let genome = [raw("2", 136_608_646, "--")];
        let imputed = HashMap::from([vcf(2, 136_608_646, ("G", "A"), 1.8, 0.95)]);
        let call = call_for(&review_calls(&genome, &imputed), "rs4988235");
        assert_eq!(call.alleles.as_deref(), Some("AA"));
        assert_eq!(call.source, DataSource::Imputed);
        assert_eq!(call.imputation_quality, Some(0.95));
    }

    #[test]
    fn a_poorly_imputed_call_is_labelled_low_quality() {
        let imputed = HashMap::from([vcf(2, 136_608_646, ("G", "A"), 0.1, 0.2)]);
        let call = call_for(&review_calls(&[], &imputed), "rs4988235");
        assert_eq!(call.alleles.as_deref(), Some("GG"));
        assert_eq!(call.source, DataSource::ImputedLowQual);
    }

    #[test]
    fn records_with_other_alleles_or_positions_are_ignored() {
        let genome = [raw("2", 136_608_647, "AA"), raw("3", 136_608_646, "AA")];
        let imputed = HashMap::from([vcf(2, 136_608_646, ("G", "C"), 2.0, 0.99)]);
        let call = call_for(&review_calls(&genome, &imputed), "rs4988235");
        assert_eq!(call.alleles, None);
        assert_eq!(call.source, DataSource::Missing);
    }

    #[test]
    fn matches_the_variants_on_the_review_page() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../frontend/www/data/variant_cards.json"
        );
        let page: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let cards = page["cards"].as_array().unwrap();
        let mut listed = 0;
        for card in cards {
            let variants = card["variants"].as_array().unwrap();
            for variant in variants {
                let rsid = variant["rsid"].as_str().unwrap();
                let known = REVIEW_VARIANTS.iter().find(|v| v.rsid == rsid).unwrap();
                assert_eq!(variant["position_grch37"].as_u64(), Some(known.position));
                assert_eq!(variant["ref"].as_str(), Some(known.ref_allele), "{rsid}");
                assert_eq!(variant["alt"].as_str(), Some(known.alt_allele), "{rsid}");
                listed += 1;
            }
            for genotype in card["genotypes"].as_array().unwrap() {
                let matches = genotype["match"].as_object().unwrap();
                assert!(!matches.is_empty());
                for (rsid, alleles) in matches {
                    let known = REVIEW_VARIANTS.iter().find(|v| v.rsid == rsid).unwrap();
                    for allele in alleles.as_str().unwrap().chars() {
                        let allele = allele.to_string();
                        assert!(allele == known.ref_allele || allele == known.alt_allele);
                    }
                }
            }
        }
        assert_eq!(listed, REVIEW_VARIANTS.len());
    }
}
