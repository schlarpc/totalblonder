//! The compression format tables as `format_widths` gives them: A/53 Part 4 Table 6.2 and
//! SCTE 43 Table 3, row by row.

use tb_m2v_verify::{Profile, format_widths};

#[test]
fn the_tables_by_class() {
    let scte = Profile::Scte43Qam256;
    // 480 lines, interlaced, 29.97 Hz: SCTE 43 has six widths, A/53 two
    assert_eq!(
        format_widths(scte, 480, false, 4),
        [720, 704, 640, 544, 528, 352]
    );
    assert_eq!(format_widths(Profile::Scte43Qam64, 480, false, 4).len(), 6);
    assert_eq!(format_widths(Profile::A53, 480, false, 4), [704, 640]);
    // 30 Hz interlaced: only 720, 704 and 640 (544, 528, 352 are 29.97 Hz only)
    assert_eq!(format_widths(scte, 480, false, 5), [720, 704, 640]);
    // 480 progressive at 59.94 Hz
    assert_eq!(format_widths(scte, 480, true, 7), [720, 704, 640]);
    // 1080 lines: 1920 and, in SCTE 43, 1440
    assert_eq!(format_widths(scte, 1080, false, 4), [1920, 1440]);
    assert_eq!(format_widths(scte, 1080, true, 4), [1920, 1440]);
    assert_eq!(format_widths(Profile::A53, 1080, false, 4), [1920]);
    // no 1080-line format at 59.94 Hz; 720 lines progressive only
    assert!(format_widths(scte, 1080, true, 7).is_empty());
    assert_eq!(format_widths(scte, 720, true, 7), [1280]);
    assert!(format_widths(scte, 720, false, 4).is_empty());
    // H.262 alone has no table
    assert!(format_widths(Profile::H262, 480, false, 4).is_empty());
}
