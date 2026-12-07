# Strict YAML checks for scripts/lint-deploy.sh.
#
#   ruby yaml-lint.rb dup FILE...      duplicate mapping keys
#   ruby yaml-lint.rb compose FILE...  duplicate keys, and every published
#                                      port bound to 127.0.0.1
#
# FILE `-` reads standard input and names it YAML_LINT_LABEL in messages.
# Helm, yq and compose all keep the last of two equal keys without a word,
# so this walks the parse tree rather than the loaded values. Keys compare
# by their text: Helm turns values into JSON, where `1` and "1" are one key.
# Exit 1 lists every finding; a file that does not parse is a finding too.
require 'psych'

LOOPBACK = '127.0.0.1'.freeze

def scalar_text(node)
  node.is_a?(Psych::Nodes::Scalar) ? node.value : nil
end

def each_pair(mapping)
  mapping.children.each_slice(2) { |key, value| yield key, value }
end

def duplicate_keys(node, path, label, findings)
  case node
  when Psych::Nodes::Mapping
    seen = {}
    each_pair(node) do |key, value|
      text = scalar_text(key)
      if text && text != '<<'
        if seen.key?(text)
          findings << "#{label}:#{key.start_line + 1}: duplicate key " \
                      "#{path}#{text} (first at line #{seen[text] + 1})"
        else
          seen[text] = key.start_line
        end
      end
      duplicate_keys(value, "#{path}#{text || '?'}.", label, findings)
    end
  when Psych::Nodes::Sequence
    node.children.each_with_index do |child, i|
      duplicate_keys(child, "#{path}#{i}.", label, findings)
    end
  when Psych::Nodes::Stream, Psych::Nodes::Document
    node.children.each { |child| duplicate_keys(child, path, label, findings) }
  end
end

def mapping_value(mapping, name)
  return nil unless mapping.is_a?(Psych::Nodes::Mapping)

  found = nil
  each_pair(mapping) { |key, value| found = value if scalar_text(key) == name }
  found
end

# A short-syntax entry binds loopback only when it starts with the address;
# a long-syntax entry when its host_ip is the address.
def loopback_port?(entry)
  case entry
  when Psych::Nodes::Scalar
    entry.value.start_with?("#{LOOPBACK}:")
  when Psych::Nodes::Mapping
    scalar_text(mapping_value(entry, 'host_ip')) == LOOPBACK
  else
    false
  end
end

def describe_port(entry)
  text = scalar_text(entry)
  return text.inspect if text

  host_ip = scalar_text(mapping_value(entry, 'host_ip'))
  "long syntax with host_ip #{host_ip ? host_ip.inspect : 'unset'}"
end

def open_ports(doc, label, findings)
  services = mapping_value(doc.root, 'services')
  return unless services.is_a?(Psych::Nodes::Mapping)

  each_pair(services) do |name, service|
    ports = mapping_value(service, 'ports')
    next unless ports

    unless ports.is_a?(Psych::Nodes::Sequence)
      findings << "#{label}:#{ports.start_line + 1}: services." \
                  "#{scalar_text(name)}.ports is not a list"
      next
    end
    ports.children.each do |entry|
      next if loopback_port?(entry)

      findings << "#{label}:#{entry.start_line + 1}: services." \
                  "#{scalar_text(name)} publishes #{describe_port(entry)} " \
                  "on every interface; bind it to #{LOOPBACK}"
    end
  end
end

mode = ARGV.shift
unless %w[dup compose].include?(mode) && !ARGV.empty?
  warn 'usage: yaml-lint.rb dup|compose FILE...'
  exit 2
end

findings = []
ARGV.each do |file|
  label = file == '-' ? ENV.fetch('YAML_LINT_LABEL', 'stdin') : file
  begin
    text = file == '-' ? $stdin.read : File.read(file)
    stream = Psych.parse_stream(text, filename: label)
  rescue Psych::SyntaxError, SystemCallError => e
    findings << "#{label}: #{e.message}"
    next
  end
  duplicate_keys(stream, '', label, findings)
  next unless mode == 'compose'

  stream.children.each { |doc| open_ports(doc, label, findings) }
end

findings.each { |finding| warn finding }
exit(findings.empty? ? 0 : 1)
