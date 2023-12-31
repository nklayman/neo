int log2Ceil(int n) {
  var log = 0;
  var value = n;
  while (value > 0) {
    log++;
    value >>= 1;
  }
  return log;
}
