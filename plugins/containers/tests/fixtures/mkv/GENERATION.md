# Matroska fixtures

`mkvmerge.mks`, mkvmerge 103.0, two caption tracks of 30 lines, three lines at each time:

    mkvmerge --deterministic 1 --no-date --disable-track-statistics-tags --cluster-length 5000ms \
      -o mkvmerge.mks lines.srt lines.ass

Line n of both starts at n / 3 * 1700 ms and lasts 300 + n % 5 * 700 ms.
