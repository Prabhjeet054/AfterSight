# Audio recording consent by jurisdiction

> **This is not legal advice.** It is a summary written by software developers to design consent prompts. Laws change, courts disagree, and the answer can depend on facts this table cannot capture: where each participant is, whether the conversation is "private" or "confidential", whether it is a phone call or in person, and what the recording is used for. If you need to know whether you may record a conversation, ask a lawyer qualified where you and the other people are.

Last reviewed: 2026-12-12. Review this table before every release that changes consent behaviour, and at least every six months.

## How Aftersight uses this table

Prompt P1-12 builds the consent flow from this file ([ADR 0021](adr/0021-audio-off-by-default-and-consent.md), [ADR 0035](adr/0035-consent-flow-and-audio-controls.md)). `crates/aftersight-config/src/jurisdiction.rs` reads the tables below at compile time, so a row added here is in the picker after a rebuild:

- The jurisdiction picker lists the **Code** column. Settings store it in `consent.jurisdiction`.
- `one_party`: the meeting start shows a small reminder. The user is a participant, so their consent is the one that counts, but other people may still object, and the user may be in a call with people in all-party places.
- `all_party`, `mixed`, and `unclear` are all treated as **all-party**: each meeting shows the consent notice with the copyable message, and only the user's own microphone is recorded until they choose "Recording OK". When in doubt the product chooses the stricter rule.
- A user can make the behaviour stricter for their own jurisdiction, never looser.
- A member state of the EU that has no row uses the `EU` row; an Australian user must pick a state or territory, or gets the `AU` row.

**Calls across jurisdictions.** When participants are in different places, the stricter law may apply. For example, California's Supreme Court applied California's all-party rule to calls recorded in Georgia (*Kearney v. Salomon Smith Barney*, 2006). The notice text says this, and the product never relaxes the rule because the user's own jurisdiction is one-party.

**Being a participant matters.** "One-party" means that one participant (you) may consent for the conversation. It never permits recording a conversation you are not part of. In `always` mode, Aftersight can capture conversations near the microphone that the user is not part of; the consent screen says so.

## Sources

US state rows cite the Reporters Committee for Freedom of the Press *Reporter's Recording Guide* page for that state, which cites the statutes and cases summarized here. The Digital Media Law Project guide (<https://www.dmlp.org/legal-guide/state-law-recording>) is a second summary, but it is no longer updated: for example, it still describes the Illinois statute as struck down, although Illinois re-enacted an all-party rule in December 2014.

Sources marked † are official texts that could not be read by automated fetching on 2026-12-12 (the host refused, timed out, or served the page without the Act's text), so the link and the summary were not checked against the page that day. A person must open each † link in a browser and confirm it before Prompt P1-12 ships the jurisdiction picker. Unmarked links loaded on 2026-12-12. Of those, the federal statute, § 201 StGB, the Queensland Act, and the Reporters Committee California page were read against the summary; the other Reporters Committee state pages follow the same confirmed URL pattern but were not each read, so check a row's page before relying on it.

## United States

Federal law is one-party. Most states follow it; the states below marked all-party or mixed are stricter. Statute citations are as given by the source.

| Code | Jurisdiction | Rule | `rule` value | Law (summary) | Source |
| --- | --- | --- | --- | --- | --- |
| `US` | United States (federal) | One-party | `one_party` | 18 U.S.C. § 2511(2)(d): a party to the communication, or someone with one party's prior consent, may record, unless for a criminal or tortious purpose. State law can be stricter and usually decides. | <https://www.law.cornell.edu/uscode/text/18/2511> |
| `US-AL` | Alabama | One-party | `one_party` | Ala. Code § 13A-11-30, -31 | <https://reporterscommittee.org/reporters-recording-guide/alabama> |
| `US-AK` | Alaska | One-party | `one_party` | Alaska Stat. § 42.20.310 | <https://reporterscommittee.org/reporters-recording-guide/alaska> |
| `US-AZ` | Arizona | One-party | `one_party` | A.R.S. § 13-3005, -3012 | <https://reporterscommittee.org/reporters-recording-guide/arizona> |
| `US-AR` | Arkansas | One-party | `one_party` | Ark. Code § 5-60-120 | <https://reporterscommittee.org/reporters-recording-guide/arkansas> |
| `US-CA` | California | All-party | `all_party` | Cal. Penal Code § 632 (confidential communications); § 632.7 (cellular/cordless calls) | <https://reporterscommittee.org/reporters-recording-guide/california> |
| `US-CO` | Colorado | One-party | `one_party` | C.R.S. § 18-9-303, -304 | <https://reporterscommittee.org/reporters-recording-guide/colorado> |
| `US-CT` | Connecticut | Mixed / unclear → treated as all-party | `mixed` | Conn. Gen. Stat. § 52-570d (civil: all parties to a telephone call); § 53a-187, -189 (criminal: one party) | <https://reporterscommittee.org/reporters-recording-guide/connecticut> |
| `US-DE` | Delaware | Mixed / unclear → treated as all-party | `mixed` | 11 Del. C. § 2402 (one party) conflicts with § 1335 (privacy offence); courts have read them differently | <https://reporterscommittee.org/reporters-recording-guide/delaware> |
| `US-DC` | District of Columbia | One-party | `one_party` | D.C. Code § 23-542 | <https://reporterscommittee.org/reporters-recording-guide/district-of-columbia> |
| `US-FL` | Florida | All-party | `all_party` | Fla. Stat. § 934.03(2)(d) | <https://reporterscommittee.org/reporters-recording-guide/florida> |
| `US-GA` | Georgia | One-party | `one_party` | O.C.G.A. § 16-11-62, -66 | <https://reporterscommittee.org/reporters-recording-guide/georgia> |
| `US-HI` | Hawaii | One-party | `one_party` | Haw. Rev. Stat. § 803-42 (devices installed in a private place need all occupants' consent, § 711-1111) | <https://reporterscommittee.org/reporters-recording-guide/hawaii> |
| `US-ID` | Idaho | One-party | `one_party` | Idaho Code § 18-6702 | <https://reporterscommittee.org/reporters-recording-guide/idaho> |
| `US-IL` | Illinois | All-party | `all_party` | 720 ILCS 5/14-2 as amended in 2014 (P.A. 98-1142) after People v. Melongo and People v. Clark struck down the earlier statute; covers surreptitious recording of private conversations | <https://reporterscommittee.org/reporters-recording-guide/illinois> |
| `US-IN` | Indiana | One-party | `one_party` | Ind. Code § 35-33.5-1-5, § 35-31.5-2-176 | <https://reporterscommittee.org/reporters-recording-guide/indiana> |
| `US-IA` | Iowa | One-party | `one_party` | Iowa Code § 727.8, § 808B.2 | <https://reporterscommittee.org/reporters-recording-guide/iowa> |
| `US-KS` | Kansas | One-party | `one_party` | K.S.A. § 21-6101 | <https://reporterscommittee.org/reporters-recording-guide/kansas> |
| `US-KY` | Kentucky | One-party | `one_party` | KRS § 526.010, .020 | <https://reporterscommittee.org/reporters-recording-guide/kentucky> |
| `US-LA` | Louisiana | One-party | `one_party` | La. R.S. § 15:1303 | <https://reporterscommittee.org/reporters-recording-guide/louisiana> |
| `US-ME` | Maine | One-party | `one_party` | 15 M.R.S. § 709, 710 | <https://reporterscommittee.org/reporters-recording-guide/maine> |
| `US-MD` | Maryland | All-party | `all_party` | Md. Code, Cts. & Jud. Proc. § 10-402 | <https://reporterscommittee.org/reporters-recording-guide/maryland> |
| `US-MA` | Massachusetts | All-party | `all_party` | Mass. Gen. Laws ch. 272 § 99 (bans secret recording; open recording with knowledge of all parties is allowed) | <https://reporterscommittee.org/reporters-recording-guide/massachusetts> |
| `US-MI` | Michigan | Mixed / unclear → treated as all-party | `mixed` | MCL § 750.539c (eavesdropping); Sullivan v. Gray (1982) held a participant may record, but the statute text reads as all-party | <https://reporterscommittee.org/reporters-recording-guide/michigan> |
| `US-MN` | Minnesota | One-party | `one_party` | Minn. Stat. § 626A.02 | <https://reporterscommittee.org/reporters-recording-guide/minnesota> |
| `US-MS` | Mississippi | One-party | `one_party` | Miss. Code § 41-29-531 | <https://reporterscommittee.org/reporters-recording-guide/mississippi> |
| `US-MO` | Missouri | One-party | `one_party` | Mo. Rev. Stat. § 542.402 | <https://reporterscommittee.org/reporters-recording-guide/missouri> |
| `US-MT` | Montana | All-party | `all_party` | Mont. Code § 45-8-213 (exceptions for public officials and some business calls) | <https://reporterscommittee.org/reporters-recording-guide/montana> |
| `US-NE` | Nebraska | One-party | `one_party` | Neb. Rev. Stat. § 86-290 | <https://reporterscommittee.org/reporters-recording-guide/nebraska> |
| `US-NV` | Nevada | Mixed / unclear → treated as all-party | `mixed` | NRS 200.620 (telephone and wire: all parties, Lane v. Allstate, 1998); NRS 200.650 (in person: one party) | <https://reporterscommittee.org/reporters-recording-guide/nevada> |
| `US-NH` | New Hampshire | All-party | `all_party` | N.H. RSA 570-A:2 | <https://reporterscommittee.org/reporters-recording-guide/new-hampshire> |
| `US-NJ` | New Jersey | One-party | `one_party` | N.J.S.A. 2A:156A-4 | <https://reporterscommittee.org/reporters-recording-guide/new-jersey> |
| `US-NM` | New Mexico | One-party | `one_party` | N.M. Stat. § 30-12-1 | <https://reporterscommittee.org/reporters-recording-guide/new-mexico> |
| `US-NY` | New York | One-party | `one_party` | N.Y. Penal Law § 250.00, 250.05 | <https://reporterscommittee.org/reporters-recording-guide/new-york> |
| `US-NC` | North Carolina | One-party | `one_party` | N.C. Gen. Stat. § 15A-287 | <https://reporterscommittee.org/reporters-recording-guide/north-carolina> |
| `US-ND` | North Dakota | One-party | `one_party` | N.D. Cent. Code § 12.1-15-02 | <https://reporterscommittee.org/reporters-recording-guide/north-dakota> |
| `US-OH` | Ohio | One-party | `one_party` | Ohio Rev. Code § 2933.52 | <https://reporterscommittee.org/reporters-recording-guide/ohio> |
| `US-OK` | Oklahoma | One-party | `one_party` | 13 Okla. Stat. § 176.4 | <https://reporterscommittee.org/reporters-recording-guide/oklahoma> |
| `US-OR` | Oregon | Mixed / unclear → treated as all-party | `mixed` | ORS 165.540 (telecommunications: one party; in-person conversations: all parties must be informed) | <https://reporterscommittee.org/reporters-recording-guide/oregon> |
| `US-PA` | Pennsylvania | All-party | `all_party` | 18 Pa. C.S. § 5703, 5704 | <https://reporterscommittee.org/reporters-recording-guide/pennsylvania> |
| `US-RI` | Rhode Island | One-party | `one_party` | R.I. Gen. Laws § 11-35-21 | <https://reporterscommittee.org/reporters-recording-guide/rhode-island> |
| `US-SC` | South Carolina | One-party | `one_party` | S.C. Code § 17-30-30 | <https://reporterscommittee.org/reporters-recording-guide/south-carolina> |
| `US-SD` | South Dakota | One-party | `one_party` | S.D. Codified Laws § 23A-35A-20 | <https://reporterscommittee.org/reporters-recording-guide/south-dakota> |
| `US-TN` | Tennessee | One-party | `one_party` | Tenn. Code § 39-13-601 | <https://reporterscommittee.org/reporters-recording-guide/tennessee> |
| `US-TX` | Texas | One-party | `one_party` | Tex. Penal Code § 16.02 | <https://reporterscommittee.org/reporters-recording-guide/texas> |
| `US-UT` | Utah | One-party | `one_party` | Utah Code § 77-23a-4 | <https://reporterscommittee.org/reporters-recording-guide/utah> |
| `US-VT` | Vermont | One-party | `one_party` | No general recording statute; case law (State v. Geraw, 2002) limits recording inside a home | <https://reporterscommittee.org/reporters-recording-guide/vermont> |
| `US-VA` | Virginia | One-party | `one_party` | Va. Code § 19.2-62 | <https://reporterscommittee.org/reporters-recording-guide/virginia> |
| `US-WA` | Washington | All-party | `all_party` | RCW 9.73.030 | <https://reporterscommittee.org/reporters-recording-guide/washington> |
| `US-WV` | West Virginia | One-party | `one_party` | W. Va. Code § 62-1D-3 | <https://reporterscommittee.org/reporters-recording-guide/west-virginia> |
| `US-WI` | Wisconsin | One-party | `one_party` | Wis. Stat. § 968.31 | <https://reporterscommittee.org/reporters-recording-guide/wisconsin> |
| `US-WY` | Wyoming | One-party | `one_party` | Wyo. Stat. § 7-3-702 | <https://reporterscommittee.org/reporters-recording-guide/wyoming> |

## European Union, United Kingdom, Canada, Australia, India

| Code | Jurisdiction | Rule | `rule` value | Law (summary) | Source |
| --- | --- | --- | --- | --- | --- |
| `EU` | European Union (default for member states not listed) | Unclear → treated as all-party | `unclear` | No EU-wide recording-consent rule. Recording personal data is processing under the GDPR (Regulation (EU) 2016/679); Art. 2(2)(c) exempts purely personal or household activity, which work meetings may not be; Art. 9 covers biometric data. Member-state criminal law varies. | <https://eur-lex.europa.eu/eli/reg/2016/679/oj>† |
| `DE` | Germany | All-party | `all_party` | § 201 StGB: recording another person's non-publicly spoken words without authorisation ("unbefugt") is a criminal offence. Consent of the speaker is the usual authorisation. | <https://www.gesetze-im-internet.de/stgb/__201.html> |
| `FR` | France | All-party | `all_party` | Code pénal art. 226-1: capturing or recording words spoken privately or confidentially without the speaker's consent is an offence. | <https://www.legifrance.gouv.fr/codes/texte_lc/LEGITEXT000006070719/>† |
| `NL` | Netherlands | One-party | `one_party` | Wetboek van Strafrecht art. 139a: the ban on recording conversations does not apply to a participant who records it. | <https://wetten.overheid.nl/BWBR0001854/>† |
| `GB` | United Kingdom | One-party | `one_party` | Investigatory Powers Act 2016 (replacing RIPA 2000 Part 1): interception offences concern third parties; a participant recording for their own use is generally lawful. UK GDPR and the Data Protection Act 2018 apply once the recording is used beyond purely personal purposes or shared. | <https://www.legislation.gov.uk/ukpga/2016/25/contents>† |
| `CA` | Canada | One-party | `one_party` | Criminal Code s. 184(2)(a): interception with the consent of one party (originator or intended recipient) is not an offence. Applies in every province. Commercial use may also fall under PIPEDA or provincial privacy law. | <https://laws-lois.justice.gc.ca/eng/acts/c-46/section-184.html>† |
| `AU` | Australia (federal) | Unclear → treated as all-party | `unclear` | Telecommunications (Interception and Access) Act 1979 prohibits interception of a communication passing over a telecommunications system; recording by a party with a device that is not on the line is usually outside it, but each state's surveillance-devices law also applies. Pick the state. | <https://www.legislation.gov.au/C2004A02124/latest/text>† |
| `AU-NSW` | New South Wales | All-party | `all_party` | Surveillance Devices Act 2007 (NSW) s. 7: a party may record only with all parties' consent or where reasonably necessary to protect their lawful interests. | <https://www.legislation.nsw.gov.au/view/html/inforce/current/act-2007-064>† |
| `AU-VIC` | Victoria | One-party | `one_party` | Surveillance Devices Act 1999 (Vic) s. 6: the prohibition on recording private conversations does not apply to a party to the conversation. Publishing the recording is restricted (s. 11). | <https://www.legislation.vic.gov.au/in-force/acts/surveillance-devices-act-1999>† |
| `AU-QLD` | Queensland | One-party | `one_party` | Invasion of Privacy Act 1971 (Qld) s. 43(2)(a): the offence does not apply where the person using the listening device is a party to the private conversation. | <https://www.legislation.qld.gov.au/view/whole/html/inforce/2024-07-01/act-1971-050> |
| `AU-WA` | Western Australia | All-party | `all_party` | Surveillance Devices Act 1998 (WA) s. 5: a party may record only with all principal parties' consent or under the public-interest and lawful-interest exceptions. | <https://www.legislation.wa.gov.au/legislation/statutes.nsf/law_a1919.html>† |
| `AU-SA` | South Australia | All-party | `all_party` | Surveillance Devices Act 2016 (SA) s. 4: consent of all parties, with exceptions for lawful interests and the public interest. | <https://www.legislation.sa.gov.au/lz?path=%2FC%2FA%2FSURVEILLANCE%20DEVICES%20ACT%202016>† |
| `AU-TAS` | Tasmania | All-party | `all_party` | Listening Devices Act 1991 (Tas) s. 5: all principal parties must consent, with limited exceptions. | <https://www.legislation.tas.gov.au/view/html/inforce/current/act-1991-021>† |
| `AU-ACT` | Australian Capital Territory | All-party | `all_party` | Listening Devices Act 1992 (ACT) s. 4: all principal parties must consent, with limited exceptions. | <https://www.legislation.act.gov.au/a/1992-57/>† |
| `AU-NT` | Northern Territory | One-party | `one_party` | Surveillance Devices Act 2007 (NT) s. 11: a party to a private conversation may record it. | <https://legislation.nt.gov.au/Legislation/SURVEILLANCE-DEVICES-ACT-2007>† |
| `IN` | India | Unclear → treated as all-party | `unclear` | No statute addresses a participant recording a private conversation. Courts have admitted such recordings as evidence (R.M. Malkani v. State of Maharashtra, 1973), but privacy is a fundamental right (K.S. Puttaswamy v. Union of India, 2017), and the Digital Personal Data Protection Act 2023 governs processing of personal data except for purely personal or domestic purposes. Treated as all-party until the law is clearer. | <https://www.indiacode.nic.in/>† |

## Biometric data (speaker voiceprints)

Speaker identification creates voiceprints. Aftersight keeps them only for the length of a meeting unless the user turns on `audio.remember_speakers`, which first shows this notice ([PRIVACY.md](PRIVACY.md#speaker-names)).

This notice is version 1. Acknowledging it sets `consent.biometric_notice_version` to 1; `audio.remember_speakers` cannot be turned on below that (AS-CONFIG-050). A change to this section that changes what the user agrees to must raise `BIOMETRIC_NOTICE_VERSION` in `aftersight-config`, which asks again.

| Law | Where | What it requires | Source |
| --- | --- | --- | --- |
| GDPR Art. 9 | EU / EEA | Biometric data processed to uniquely identify a person is special-category data; processing needs explicit consent or another Art. 9(2) ground. Purely personal or household activity is outside the GDPR (Art. 2(2)(c)); work use may not be. | <https://eur-lex.europa.eu/eli/reg/2016/679/oj>† |
| UK GDPR Art. 9 | United Kingdom | Same structure as the EU GDPR, via the Data Protection Act 2018. | <https://www.legislation.gov.uk/ukpga/2018/12/contents>† |
| Biometric Information Privacy Act (740 ILCS 14) | Illinois | "Voiceprint" is a biometric identifier. A private entity must give written notice, publish a retention policy, and obtain a written release before collecting one; private right of action with statutory damages. Whether it reaches an individual using a local tool is unsettled; Aftersight treats it as if it applies. | <https://www.ilga.gov/legislation/ilcs/ilcs3.asp?ActID=3004&ChapterID=57>† |
| Capture or Use of Biometric Identifier (Tex. Bus. & Com. Code § 503.001) | Texas | Notice and consent before capturing a biometric identifier, including a voiceprint, for a commercial purpose. | <https://statutes.capitol.texas.gov/Docs/BC/htm/BC.503.htm>† |
| RCW 19.375 | Washington | Notice and consent before enrolling a biometric identifier for a commercial purpose. | <https://app.leg.wa.gov/RCW/default.aspx?cite=19.375>† |

## Not covered

Other countries and US territories, workplace-monitoring and employment rules, sector rules (health, finance, call-centre regulations), rules on publishing or sharing recordings (which are often stricter than rules on making them), and rules for recording minors. Contributions to this table need a source link for every row.
