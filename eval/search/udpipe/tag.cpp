// Experimental C ABI for the UDPipe source shipped by udpipe-rs 0.2.0.
#include "udpipe.h"
#include <memory>
using namespace ufal::udpipe;
using emit = void (*)(void*, const char*, size_t, const char*, size_t, bool);
using split = void (*)(void*, const char*, size_t, void (*)(void*, const char*, size_t));
extern "C" model* briefly_load(const char* path) { try { return model::load(path); } catch (...) { return nullptr; } }
extern "C" void briefly_free(model* m) { delete m; }
extern "C" bool briefly_tag(const model* m, const char* text, size_t len, void* target, emit output, split tokenize) {
  try {
    std::unique_ptr<input_format> input(m->new_tokenizer(model::TOKENIZER_RANGES));
    if (!input) return false;
    input->set_text(string_piece(text, len));
    std::vector<size_t> bytes;
    if (tokenize) {
      for (size_t i = 0; i < len; ++i)
        if ((static_cast<unsigned char>(text[i]) & 0xc0) != 0x80) bytes.push_back(i);
      bytes.push_back(len);
    }
    sentence native, custom;
    std::string error;
    while (input->next_sentence(native, error)) {
      sentence* current = &native;
      if (tokenize) {
        size_t first = bytes.size(), last = 0;
        auto extend = [&](const token& t) {
          size_t a, b;
          if (t.get_token_range(a,b)) { if (a < first) first = a; if (last < b) last = b; }
        };
        for (size_t i = 1; i < native.words.size(); ++i) extend(native.words[i]);
        for (const auto& t : native.multiword_tokens) extend(t);
        if (first >= last || last >= bytes.size()) return false;
        custom.clear();
        tokenize(&custom, text + bytes[first], bytes[last] - bytes[first],
                 [](void* s, const char* p, size_t n) { static_cast<sentence*>(s)->add_word(string_piece(p,n)); });
        current = &custom;
      }
      if (!m->tag(*current, model::DEFAULT, error)) return false;
      for (size_t i = 1; i < current->words.size(); ++i) {
        const auto& w = current->words[i];
        output(target, w.form.data(), w.form.size(), w.lemma.data(), w.lemma.size(), w.upostag == "PUNCT");
      }
    }
    return error.empty();
  } catch (...) { return false; }
}
