package main

import (
	"errors"
	"regexp"
	"strings"
)

// Longest PIX key the DICT accepts (an e-mail key).
const maxPixKeyLength = 77

var (
	pixPhonePattern  = regexp.MustCompile(`^\+55\d{10,11}$`)
	pixEmailPattern  = regexp.MustCompile(`^[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}$`)
	pixRandomPattern = regexp.MustCompile(`^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$`)
	onlyDigits       = regexp.MustCompile(`^\d+$`)

	cpfWeights  = []int{11, 10, 9, 8, 7, 6, 5, 4, 3, 2}
	cnpjWeights = []int{6, 5, 4, 3, 2, 9, 8, 7, 6, 5, 4, 3, 2}
)

// validatePixKey rejects keys that cannot be valid for their type. It runs before the
// customer sends any USDT, because a payout that fails afterwards needs manual work.
func validatePixKey(keyType, key string) error {
	if len(key) > maxPixKeyLength {
		return errors.New("pix_key is too long")
	}
	switch keyType {
	case "CPF":
		if !hasValidCheckDigits(key, 11, cpfWeights) {
			return errors.New("pix_key must be a valid CPF: 11 digits, no punctuation")
		}
	case "CNPJ":
		if !hasValidCheckDigits(key, 14, cnpjWeights) {
			return errors.New("pix_key must be a valid CNPJ: 14 digits, no punctuation")
		}
	case "PHONE":
		if !pixPhonePattern.MatchString(key) {
			return errors.New("pix_key must be a phone number like +5511999998888")
		}
	case "EMAIL":
		if !pixEmailPattern.MatchString(key) {
			return errors.New("pix_key must be an e-mail address")
		}
	case "RANDOM":
		if !pixRandomPattern.MatchString(key) {
			return errors.New("pix_key must be a random key (UUID)")
		}
	default:
		return errors.New("pix_key_type must be EMAIL, CPF, CNPJ, PHONE or RANDOM")
	}
	return nil
}

// hasValidCheckDigits checks the two mod-11 check digits of a CPF or CNPJ. weights holds
// the weights for the second digit; the first digit uses the same list minus its head.
func hasValidCheckDigits(document string, length int, weights []int) bool {
	if len(document) != length || !onlyDigits.MatchString(document) {
		return false
	}
	if strings.Count(document, document[:1]) == length {
		return false // 000..., 111... pass the math but are not real documents
	}
	digits := make([]int, length)
	for i, char := range document {
		digits[i] = int(char - '0')
	}
	body := length - 2
	return digits[body] == checkDigit(digits[:body], weights[1:]) &&
		digits[body+1] == checkDigit(digits[:body+1], weights)
}

func checkDigit(digits, weights []int) int {
	sum := 0
	for i, digit := range digits {
		sum += digit * weights[i]
	}
	remainder := sum % 11
	if remainder < 2 {
		return 0
	}
	return 11 - remainder
}
