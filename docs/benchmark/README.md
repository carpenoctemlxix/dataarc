# All measurements

Written by `tests/oracle/charts.py` from [results.tsv](results.tsv).

Each number is a median over 5 runs (3 for the reporting queries and the runs on one core); the range is the lowest and highest run. The last column says how many times as fast DataArc is.

Intel i5-8400 (6 cores), 64 GB, SATA SSD, Windows 11. SQLite 3.50.4.

## Queries on 2 million rows

| | DataArc | range | SQLite | range | |
|---|--:|--:|--:|--:|--:|
| Six aggregates | 8.7 ms | 8.4 ms to 8.9 ms | 332 ms | 329 ms to 342 ms | 38× |
| Sum of a product | 8.3 ms | 8.0 ms to 8.7 ms | 172 ms | 171 ms to 176 ms | 21× |
| Count with a filter | 7.7 ms | 7.6 ms to 7.8 ms | 148 ms | 147 ms to 153 ms | 19× |
| Conditional sums | 14 ms | 14 ms to 15 ms | 233 ms | 233 ms to 240 ms | 16× |
| Read every row out | 448 ms | 443 ms to 450 ms | 677 ms | 669 ms to 689 ms | 1.5× |
| Count all rows | 808 µs | 690 µs to 823 µs | 235 µs | 231 µs to 430 µs | **0.29×** |
| Group by two columns | 12 ms | 12 ms to 14 ms | 1.7 s | 1.7 s to 1.8 s | 141× |
| Group by 10 groups | 11 ms | 10 ms to 12 ms | 1.5 s | 1.5 s to 1.9 s | 138× |
| Group by a text column | 21 ms | 21 ms to 29 ms | 2.2 s | 2.1 s to 2.3 s | 103× |
| Count distinct texts | 27 ms | 27 ms to 34 ms | 760 ms | 756 ms to 799 ms | 28× |
| Group by many groups | 94 ms | 92 ms to 104 ms | 1.5 s | 1.5 s to 1.6 s | 16× |
| HAVING | 70 ms | 69 ms to 77 ms | 108 ms | 108 ms to 110 ms | 1.5× |
| Count distinct numbers | 200 ms | 198 ms to 233 ms | 30 ms | 30 ms to 31 ms | **0.15×** |
| Left join | 10 ms | 10 ms to 11 ms | 1.5 s | 1.5 s to 1.6 s | 142× |
| Join three tables | 57 ms | 56 ms to 59 ms | 4.9 s | 4.8 s to 5.0 s | 86× |
| Join and group | 33 ms | 32 ms to 33 ms | 2.6 s | 2.6 s to 2.6 s | 79× |
| Join with a narrow filter | 1.1 ms | 1.0 ms to 1.4 ms | 8.9 ms | 8.6 ms to 9.0 ms | 7.9× |
| Join the table to itself | 117 ms | 116 ms to 122 ms | 300 ms | 293 ms to 301 ms | 2.6× |
| Correlated subquery | 186 ms | 184 ms to 191 ms | 32.3 s | 32.1 s to 32.4 s | 174× |
| WITH used twice | 18 ms | 18 ms to 20 ms | 1.9 s | 1.9 s to 1.9 s | 103× |
| NOT EXISTS | 14 ms | 14 ms to 14 ms | 655 ms | 645 ms to 668 ms | 46× |
| IN with a subquery | 11 ms | 10 ms to 12 ms | 152 ms | 150 ms to 156 ms | 14× |
| UNION | 27 ms | 27 ms to 28 ms | 350 ms | 344 ms to 355 ms | 13× |
| EXCEPT | 166 ms | 164 ms to 189 ms | 609 ms | 607 ms to 611 ms | 3.7× |
| Sort all rows | 257 ms | 253 ms to 259 ms | 2.5 s | 2.5 s to 2.5 s | 9.7× |
| Sort all rows by text | 558 ms | 550 ms to 565 ms | 2.4 s | 2.4 s to 2.4 s | 4.3× |
| Sort and keep 100 | 47 ms | 46 ms to 48 ms | 193 ms | 187 ms to 194 ms | 4.1× |
| Running total | 388 ms | 384 ms to 394 ms | 4.2 s | 4.2 s to 4.3 s | 11× |
| Top 3 per customer | 349 ms | 349 ms to 353 ms | 3.6 s | 3.6 s to 3.7 s | 10× |
| Difference to the row before | 317 ms | 313 ms to 321 ms | 2.7 s | 2.6 s to 2.7 s | 8.4× |
| Moving average | 228 ms | 227 ms to 233 ms | 1.4 s | 1.3 s to 1.4 s | 6.0× |
| LIKE 'tag12%' | 11 ms | 11 ms to 11 ms | 166 ms | 165 ms to 168 ms | 16× |
| LIKE '%99%' | 15 ms | 15 ms to 16 ms | 185 ms | 183 ms to 187 ms | 12× |
| Text functions | 338 ms | 316 ms to 386 ms | 546 ms | 540 ms to 553 ms | 1.6× |

## Lookups, loading and changes

| | DataArc | range | SQLite | range | |
|---|--:|--:|--:|--:|--:|
| 1,000 rows by key range | 50 µs | 49 µs to 52 µs | 83 µs | 83 µs to 84 µs | 1.7× |
| 20 rows by index | 25 µs | 24 µs to 26 µs | 21 µs | 21 µs to 22 µs | **0.83×** |
| One row by primary key | 14 µs | 14 µs to 15 µs | 5.1 µs | 5.0 µs to 5.2 µs | **0.36×** |
| Join 20 rows to two tables | 118 µs | 114 µs to 120 µs | 31 µs | 30 µs to 31 µs | **0.26×** |
| Delete a tenth of the rows | 335 ms | 330 ms to 352 ms | 1.4 s | 1.3 s to 1.4 s | 4.1× |
| Create an index on text | 694 ms | 683 ms to 767 ms | 2.5 s | 2.4 s to 2.6 s | 3.6× |
| Create an index on numbers | 702 ms | 655 ms to 983 ms | 2.0 s | 1.9 s to 2.1 s | 2.9× |
| Update an indexed column | 1.2 s | 1.2 s to 1.5 s | 1.6 s | 1.5 s to 1.6 s | 1.3× |
| Copy the table | 1.3 s | 1.2 s to 1.6 s | 1.4 s | 1.3 s to 1.6 s | 1.1× |
| Drop a column | 1.6 s | 1.5 s to 1.7 s | 1.2 s | 1.2 s to 1.3 s | **0.76×** |
| Insert a tenth, foreign key | 206 ms | 204 ms to 225 ms | 149 ms | 144 ms to 151 ms | **0.72×** |
| Update a tenth of the rows | 1.3 s | 1.3 s to 1.8 s | 902 ms | 850 ms to 1.2 s | **0.68×** |
| Load 2 million rows | 9.7 s | 9.5 s to 12.8 s | 2.2 s | 1.9 s to 3.7 s | **0.23×** |
| Load 100,000 rows | 399 ms | 392 ms to 563 ms | 64 ms | 63 ms to 105 ms | **0.16×** |
| Add a column | 1.6 s | 1.6 s to 1.7 s | 1.5 ms | 1.2 ms to 2.1 ms | **0.00092×** |

## 22 queries modelled on TPC-H

| | DataArc | range | SQLite | range | |
|---|--:|--:|--:|--:|--:|
| Q1 | 54 ms | 54 ms to 55 ms | 5.6 s | 5.5 s to 5.6 s | 102× |
| Q2 | 23 ms | 22 ms to 23 ms | 12 ms | 12 ms to 12 ms | **0.53×** |
| Q3 | 41 ms | 41 ms to 41 ms | 503 ms | 501 ms to 504 ms | 12× |
| Q4 | 87 ms | 87 ms to 88 ms | 84 ms | 84 ms to 84 ms | 1.0× |
| Q5 | 47 ms | 47 ms to 47 ms | 248 ms | 248 ms to 250 ms | 5.3× |
| Q6 | 23 ms | 23 ms to 23 ms | 356 ms | 355 ms to 362 ms | 15× |
| Q7 | 48 ms | 47 ms to 48 ms | 2.3 s | 2.3 s to 2.4 s | 49× |
| Q8 | 13 ms | 13 ms to 13 ms | 541 ms | 537 ms to 544 ms | 43× |
| Q9 | 1.1 s | 1.0 s to 1.1 s | 2.2 s | 2.2 s to 2.3 s | 2.1× |
| Q10 | 62 ms | 62 ms to 62 ms | 191 ms | 191 ms to 193 ms | 3.1× |
| Q11 | 7.9 ms | 7.7 ms to 8.5 ms | 96 ms | 96 ms to 97 ms | 12× |
| Q12 | 28 ms | 28 ms to 28 ms | 823 ms | 819 ms to 833 ms | 29× |
| Q13 | 101 ms | 100 ms to 102 ms | 750 ms | 741 ms to 759 ms | 7.5× |
| Q14 | 32 ms | 31 ms to 32 ms | 53 ms | 53 ms to 56 ms | 1.7× |
| Q15 | 54 ms | 54 ms to 54 ms | 155 ms | 146 ms to 156 ms | 2.9× |
| Q16 | 30 ms | 30 ms to 30 ms | 105 ms | 103 ms to 106 ms | 3.6× |
| Q17 | 2.3 ms | 2.3 ms to 2.3 ms | 45 ms | 45 ms to 46 ms | 20× |
| Q18 | 126 ms | 125 ms to 127 ms | 529 ms | 529 ms to 536 ms | 4.2× |
| Q19 | 46 ms | 46 ms to 51 ms | 3.0 s | 2.9 s to 3.0 s | 64× |
| Q20 | 239 ms | 234 ms to 253 ms | 156 ms | 151 ms to 156 ms | **0.65×** |
| Q21 | 5.5 s | 5.4 s to 5.6 s | 266 ms | 266 ms to 270 ms | **0.048×** |
| Q22 | 24 ms | 24 ms to 26 ms | 38 ms | 37 ms to 39 ms | 1.6× |

## Setup for those 22

| | DataArc | range | SQLite | range | |
|---|--:|--:|--:|--:|--:|
| Load all eight tables | 45.0 s | 44.7 s to 45.4 s | 10.1 s | 9.8 s to 12.6 s | **0.22×** |
| Create seven indexes | 4.3 s | 4.2 s to 4.4 s | 13.1 s | 13.0 s to 13.2 s | 3.1× |

## Clients

Per second, with the response time that half and 99 % of the operations stay under.

| | Clients | DataArc | half | 99 % | SQLite | half | 99 % | |
|---|--:|--:|--:|--:|--:|--:|--:|--:|
| Read one row | 1 | 75,048 | 13 µs | 19 µs | 196,042 | 5.0 µs | 6.6 µs | **0.38×** |
| Read one row | 2 | 143,948 | 14 µs | 21 µs | 324,858 | 6.0 µs | 9.8 µs | **0.44×** |
| Read one row | 4 | 275,608 | 14 µs | 20 µs | 600,999 | 6.5 µs | 9.0 µs | **0.46×** |
| Read one row | 8 | 367,216 | 15 µs | 27 µs | 840,949 | 6.7 µs | 13 µs | **0.44×** |
| Read one row | 16 | 364,618 | 16 µs | 26 µs | 864,264 | 6.7 µs | 10 µs | **0.42×** |
| Read one row | 32 | 376,930 | 15 µs | 23 µs | 902,990 | 6.8 µs | 11 µs | **0.42×** |
| Insert one row | 1 | 1,940 | 487 µs | 756 µs | 1,947 | 505 µs | 813 µs | 1.0× |
| Insert one row | 2 | 2,315 | 778 µs | 5.5 ms | 1,892 | 522 µs | 815 µs | 1.2× |
| Insert one row | 4 | 2,649 | 548 µs | 19 ms | 1,946 | 496 µs | 849 µs | 1.4× |
| Insert one row | 8 | 2,884 | 557 µs | 36 ms | 1,906 | 534 µs | 852 µs | 1.5× |
| Insert one row | 16 | 2,856 | 557 µs | 77 ms | 1,920 | 536 µs | 930 µs | 1.5× |
| Insert one row | 32 | 2,932 | 552 µs | 140 ms | 1,869 | 547 µs | 1.3 ms | 1.6× |
| Update one row | 1 | 1,977 | 478 µs | 749 µs | 1,756 | 481 µs | 779 µs | 1.1× |
| Update one row | 2 | 2,064 | 937 µs | 1.4 ms | 1,672 | 554 µs | 878 µs | 1.2× |
| Update one row | 4 | 3,588 | 942 µs | 6.0 ms | 1,760 | 528 µs | 985 µs | 2.0× |
| Update one row | 8 | 4,208 | 1.3 ms | 11 ms | 1,734 | 532 µs | 1.6 ms | 2.4× |
| Update one row | 16 | 4,498 | 2.7 ms | 19 ms | 1,788 | 521 µs | 2.4 ms | 2.5× |
| Update one row | 32 | 4,328 | 6.0 ms | 41 ms | 1,694 | 550 µs | 130 ms | 2.6× |
| Transfer: 2 updates and an insert | 1 | 1,872 | 510 µs | 791 µs | 1,488 | 474 µs | 843 µs | 1.3× |
| Transfer: 2 updates and an insert | 2 | 1,989 | 976 µs | 1.4 ms | 1,594 | 530 µs | 3.4 ms | 1.2× |
| Transfer: 2 updates and an insert | 4 | 3,480 | 1.1 ms | 1.6 ms | 1,642 | 524 µs | 6.4 ms | 2.1× |
| Transfer: 2 updates and an insert | 8 | 5,818 | 1.3 ms | 3.5 ms | 1,619 | 527 µs | 15 ms | 3.6× |
| Transfer: 2 updates and an insert | 16 | 6,338 | 2.2 ms | 8.9 ms | 1,604 | 531 µs | 74 ms | 4.0× |
| Transfer: 2 updates and an insert | 32 | 6,625 | 4.6 ms | 17 ms | 1,566 | 533 µs | 704 ms | 4.2× |
| 9 reads to 1 update | 1 | 15,020 | 14 µs | 588 µs | 15,769 | 5.4 µs | 581 µs | 1.0× |
| 9 reads to 1 update | 2 | 19,808 | 14 µs | 1.1 ms | 15,944 | 12 µs | 575 µs | 1.2× |
| 9 reads to 1 update | 4 | 34,079 | 15 µs | 1.2 ms | 15,700 | 12 µs | 593 µs | 2.2× |
| 9 reads to 1 update | 8 | 56,892 | 15 µs | 1.8 ms | 15,320 | 12 µs | 603 µs | 3.7× |
| 9 reads to 1 update | 16 | 65,492 | 17 µs | 4.1 ms | 14,768 | 12 µs | 632 µs | 4.4× |
| 9 reads to 1 update | 32 | 63,956 | 17 µs | 9.1 ms | 14,470 | 13 µs | 670 µs | 4.4× |

## Size on disk

| | DataArc | SQLite |
|---|--:|--:|
| Sales, 2 million rows, one index | 222 MB | 130 MB |
| The eight reporting tables, seven indexes | 926 MB | 624 MB |
