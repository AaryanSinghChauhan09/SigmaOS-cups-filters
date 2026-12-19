// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]

use cups_filters::{find_path, parse_convs};

#[test]
fn parse_convs_and_find_path_chains_mime_filters() {
    // Arrange
    let convs =
        "text/plain application/pdf 32 texttopdf\napplication/pdf image/pwg-raster 32 pdftopwg\n";

    // Act
    let rules = parse_convs(convs, "test.convs");
    let path = find_path(&rules, "text/plain", "image/pwg-raster").expect("filter path");

    // Assert
    assert_eq!(rules.len(), 2);
    assert_eq!(path.len(), 2);
    assert_eq!(path[0].filters, vec!["texttopdf"]);
    assert_eq!(path[1].filters, vec!["pdftopwg"]);
}
