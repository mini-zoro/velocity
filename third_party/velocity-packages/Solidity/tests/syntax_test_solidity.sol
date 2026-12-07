// SYNTAX TEST "Packages/Solidity/Solidity.sublime-syntax"

// SPDX-License-Identifier: MIT
// <- comment.line.double-slash.solidity

pragma solidity ^0.8.20;
// <- keyword.other.pragma.solidity
//     ^^^^^^^^ support.type.pragma.solidity

contract Token {
// <- storage.type.solidity
//       ^^^^^ entity.name.type.contract.solidity
    struct Account {
//  ^ storage.type.solidity
//         ^^^^^^^ entity.name.type.struct.solidity
    }

    event Transfer(address indexed from, address indexed to);
//  ^ storage.type.solidity
//        ^^^^^^^^ entity.name.function.event.solidity

    mapping(address => uint256) balances;
//  ^ storage.type.mapping.solidity
//                  ^^ keyword.operator.mapping.solidity
//                     ^ storage.type.solidity

    function transfer(address to, uint256 amount) public {
//  ^^^^^^^^ keyword.declaration.function.solidity
//           ^^^^^^^^ entity.name.function.solidity

        uint256 total = 1_000_000;
//      ^^^^ storage.type.solidity
//          ^^^ constant.numeric.solidity
//                      ^^^^^^^^^ constant.numeric.solidity

        if (amount > 0) {
//      ^^ keyword.control.solidity
//                 ^ keyword.operator.solidity
            balances[to] = amount;
        }
        emit Transfer(to, amount);
//      ^^^^ keyword.control.solidity
    }

    function owner() public view returns (address) {
        return msg.sender;
//             ^^^ support.variable.solidity
    }
}

0x000000000000000000000000000000000000dEaD
// <- constant.numeric.address.solidity

"Velocity"
// <- string.quoted.double.solidity
