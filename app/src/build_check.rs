// ==============================================================================
// build_check.rs - Genome Build Verification
// ==============================================================================
// Description: Rejects input that is not on GRCh37/hg19, which would otherwise
//              merge by position against the panel without any error. Checks
//              what a file declares about itself, then whether its positions
//              agree with the reference panel.
// Author: Matt Barham
// Created: 2026-11-30
// Modified: 2026-11-30
// Version: 1.0.0
// ==============================================================================

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;
use thiserror::Error;

use crate::models::ReferencePanelVariant;
use crate::parsers::genome23andme::Genome23Record;
use crate::parsers::vcf::VCFRecord;

/// Lengths of the GRCh37 autosomes, chromosome 1 first
const GRCH37_LENGTHS: [u64; 22] = [
    249_250_621,
    243_199_373,
    198_022_430,
    191_154_276,
    180_915_260,
    171_115_067,
    159_138_663,
    146_364_022,
    141_213_431,
    135_534_747,
    135_006_516,
    133_851_895,
    115_169_878,
    107_349_540,
    102_531_392,
    90_354_753,
    81_195_210,
    78_077_248,
    59_128_983,
    63_025_520,
    48_129_895,
    51_304_566,
];

/// Names that identify another assembly in a file's comment header
const OTHER_BUILDS: [&str; 7] = [
    "build 36", "build 38", "grch36", "grch38", "hg18", "hg38", "ncbi36",
];

/// Fewer comparable variants than this say nothing reliable about the build
const MIN_COMPARED: usize = 50;

/// Share of 23andMe records, matched to the panel by rsID, that must also
/// match it by position. Another build moves nearly all of them.
const MIN_RSID_AGREEMENT: f64 = 0.9;

/// Share of the smaller of the imputed file and the panel that must match by
/// position and alleles. Matches on another build are chance hits.
const MIN_VCF_OVERLAP: f64 = 0.1;

/// Why an input was judged not to be on GRCh37
#[derive(Error, Debug, PartialEq)]
pub enum BuildError {
    #[error("The file header names another genome build ({0}); only GRCh37/hg19 is supported")]
    DeclaredBuild(String),

    #[error(
        "Chromosome {chromosome} is declared {length} bases long, which is not GRCh37/hg19; \
         only GRCh37/hg19 is supported"
    )]
    ContigLength { chromosome: u8, length: u64 },

    #[error(
        "Position {position} lies beyond the end of chromosome {chromosome} on GRCh37/hg19; \
         only GRCh37/hg19 is supported"
    )]
    PositionOutOfRange { chromosome: u8, position: u64 },

    #[error(
        "On chromosome {chromosome} only {agreeing} of {compared} 23andMe variants are at \
         their GRCh37/hg19 positions; the genome file looks like another build"
    )]
    GenomeDiscordant {
        chromosome: u8,
        agreeing: usize,
        compared: usize,
    },

    #[error(
        "On chromosome {chromosome} only {agreeing} of {compared} imputed variants match the \
         GRCh37/hg19 reference panel; the VCF looks like another build"
    )]
    ImputedDiscordant {
        chromosome: u8,
        agreeing: usize,
        compared: usize,
    },
}

/// The leading comment lines of a 23andMe export
pub fn read_genome_header(path: impl AsRef<Path>) -> std::io::Result<Vec<String>> {
    let mut header = Vec::new();
    for line in BufReader::new(File::open(path)?).lines() {
        let line = line?;
        if !line.starts_with('#') {
            break;
        }
        header.push(line);
    }
    Ok(header)
}

/// Reject a comment header that names another build
pub fn check_genome_header(header: &[String]) -> Result<(), BuildError> {
    for line in header {
        let lower = line.to_ascii_lowercase();
        if let Some(name) = OTHER_BUILDS.iter().find(|name| lower.contains(*name)) {
            return Err(BuildError::DeclaredBuild((*name).to_string()));
        }
    }
    Ok(())
}

/// Reject declared autosome lengths that differ from GRCh37. Names may carry a
/// `chr` prefix; other contigs are ignored.
pub fn check_contigs(contigs: &[(String, u64)]) -> Result<(), BuildError> {
    for (name, length) in contigs {
        let Ok(chromosome) = name.trim_start_matches("chr").parse::<u8>() else {
            continue;
        };
        if grch37_length(chromosome).is_some_and(|expected| expected != *length) {
            return Err(BuildError::ContigLength {
                chromosome,
                length: *length,
            });
        }
    }
    Ok(())
}

/// Reject an autosomal position past the end of its GRCh37 chromosome
pub fn check_position(chromosome: u8, position: u64) -> Result<(), BuildError> {
    if grch37_length(chromosome).is_some_and(|length| position > length) {
        return Err(BuildError::PositionOutOfRange {
            chromosome,
            position,
        });
    }
    Ok(())
}

/// Compare one chromosome of the user's data with the whole panel chromosome
/// (before any quality filtering)
pub fn check_chromosome(
    chromosome: u8,
    panel: &[ReferencePanelVariant],
    genotyped: &[Genome23Record],
    imputed: &[VCFRecord],
) -> Result<(), BuildError> {
    check_genotyped(chromosome, panel, genotyped)?;
    check_imputed(chromosome, panel, imputed)
}

fn check_genotyped(
    chromosome: u8,
    panel: &[ReferencePanelVariant],
    genotyped: &[Genome23Record],
) -> Result<(), BuildError> {
    let panel_positions: HashMap<&str, u64> = panel
        .iter()
        .filter_map(|variant| Some((variant.rsid.as_deref()?, variant.position)))
        .filter(|(rsid, _)| !matches!(*rsid, "" | "."))
        .collect();

    let (mut compared, mut agreeing) = (0, 0);
    for record in genotyped {
        if let Some(&position) = panel_positions.get(record.rsid.as_str()) {
            compared += 1;
            agreeing += usize::from(position == record.position);
        }
    }

    if too_few_agree(agreeing, compared, MIN_RSID_AGREEMENT) {
        return Err(BuildError::GenomeDiscordant {
            chromosome,
            agreeing,
            compared,
        });
    }
    Ok(())
}

fn check_imputed(
    chromosome: u8,
    panel: &[ReferencePanelVariant],
    imputed: &[VCFRecord],
) -> Result<(), BuildError> {
    let panel_keys: HashSet<(u64, &str, &str)> = panel
        .iter()
        .map(|v| (v.position, v.ref_allele.as_str(), v.alt_allele.as_str()))
        .collect();

    let agreeing = imputed
        .iter()
        .filter(|r| {
            panel_keys.contains(&(r.position, r.ref_allele.as_str(), r.alt_allele.as_str()))
        })
        .count();
    let compared = imputed.len().min(panel_keys.len());

    if too_few_agree(agreeing, compared, MIN_VCF_OVERLAP) {
        return Err(BuildError::ImputedDiscordant {
            chromosome,
            agreeing,
            compared,
        });
    }
    Ok(())
}

fn too_few_agree(agreeing: usize, compared: usize, minimum: f64) -> bool {
    compared >= MIN_COMPARED && (agreeing as f64) < minimum * compared as f64
}

fn grch37_length(chromosome: u8) -> Option<u64> {
    let index = usize::from(chromosome).checked_sub(1)?;
    GRCH37_LENGTHS.get(index).copied()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const COUNT: u64 = 100;

    fn panel() -> Vec<ReferencePanelVariant> {
        (0..COUNT)
            .map(|i| ReferencePanelVariant {
                chromosome: 1,
                position: 1000 + i * 100,
                rsid: Some(format!("rs{i}")),
                ref_allele: "A".into(),
                alt_allele: "G".into(),
                phased: true,
                allele_freq: None,
                minor_allele_freq: None,
                imputation_quality: Some(0.95),
                is_typed: true,
                sample_genotypes: vec!["0|0".into(); 50],
            })
            .collect()
    }

    /// The panel's variants as the user's 23andMe records, the first `moved`
    /// of them shifted to another position
    fn genotyped(moved: u64) -> Vec<Genome23Record> {
        (0..COUNT)
            .map(|i| Genome23Record {
                rsid: format!("rs{i}"),
                chromosome: "1".into(),
                position: 1000 + i * 100 + if i < moved { 7 } else { 0 },
                genotype: "AG".into(),
            })
            .collect()
    }

    fn imputed(moved: u64) -> Vec<VCFRecord> {
        genotyped(moved)
            .into_iter()
            .map(|record| VCFRecord {
                rsid: record.rsid,
                chromosome: 1,
                position: record.position,
                ref_allele: "A".into(),
                alt_allele: "G".into(),
                dosage: 1.0,
                imputation_quality: Some(0.9),
            })
            .collect()
    }

    fn header(line: &str) -> Vec<String> {
        vec!["# This data file".into(), line.into()]
    }

    #[test]
    fn a_build_37_header_passes() {
        let line = "# We are using reference human assembly build 37 (also known as \
                    Annotation Release 104).";
        assert_eq!(check_genome_header(&header(line)), Ok(()));
        assert_eq!(check_genome_header(&[]), Ok(()));
    }

    #[test]
    fn a_header_naming_another_build_is_rejected() {
        for line in [
            "# reference human assembly build 36",
            "# reference human assembly Build 38",
            "# coordinates: GRCh38",
            "# lifted to hg38",
        ] {
            assert!(
                matches!(
                    check_genome_header(&header(line)),
                    Err(BuildError::DeclaredBuild(_))
                ),
                "{line}"
            );
        }
    }

    #[test]
    fn only_leading_comments_are_read_as_the_header() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        writeln!(file, "# first\n# second\nrs1\t1\t100\tAA\n# later").unwrap();

        let lines = read_genome_header(file.path()).unwrap();

        assert_eq!(lines, ["# first", "# second"]);
    }

    #[test]
    fn grch37_contigs_pass_and_other_lengths_do_not() {
        let grch37 = [
            ("1".to_string(), 249_250_621),
            ("chr22".to_string(), 51_304_566),
            ("X".to_string(), 1),
        ];
        assert_eq!(check_contigs(&grch37), Ok(()));

        let grch38 = [("chr1".to_string(), 248_956_422)];
        assert_eq!(
            check_contigs(&grch38),
            Err(BuildError::ContigLength {
                chromosome: 1,
                length: 248_956_422
            })
        );
    }

    #[test]
    fn positions_past_the_chromosome_end_are_rejected() {
        assert_eq!(check_position(21, 48_129_895), Ok(()));
        assert!(check_position(21, 48_129_896).is_err());
        // Not an autosome: nothing to compare with
        assert_eq!(check_position(23, u64::MAX), Ok(()));
        assert_eq!(check_position(0, u64::MAX), Ok(()));
    }

    #[test]
    fn data_on_the_panel_positions_passes() {
        let result = check_chromosome(1, &panel(), &genotyped(5), &imputed(5));
        assert_eq!(result, Ok(()));
    }

    #[test]
    fn a_genome_file_with_moved_positions_is_rejected() {
        let result = check_chromosome(1, &panel(), &genotyped(COUNT), &[]);
        assert_eq!(
            result,
            Err(BuildError::GenomeDiscordant {
                chromosome: 1,
                agreeing: 0,
                compared: 100
            })
        );
    }

    #[test]
    fn an_imputed_file_with_moved_positions_is_rejected() {
        let result = check_chromosome(1, &panel(), &[], &imputed(95));
        assert_eq!(
            result,
            Err(BuildError::ImputedDiscordant {
                chromosome: 1,
                agreeing: 5,
                compared: 100
            })
        );
    }

    /// A dense imputed file holds far more variants than the panel
    #[test]
    fn extra_imputed_variants_do_not_count_against_the_file() {
        let mut records = imputed(0);
        for i in 0..5000 {
            let mut extra = records[0].clone();
            extra.position = 1_000_000 + i;
            records.push(extra);
        }

        assert_eq!(check_chromosome(1, &panel(), &[], &records), Ok(()));
    }

    #[test]
    fn too_few_variants_give_no_verdict() {
        let few = MIN_COMPARED - 1;
        let result = check_chromosome(
            1,
            &panel(),
            &genotyped(COUNT)[..few],
            &imputed(COUNT)[..few],
        );
        assert_eq!(result, Ok(()));
    }
}
